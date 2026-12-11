//! Thin OS VFS Host Controller (`layr2 host`) bridging CLI commands to live LayrFS mounts
//! (`FuseHub` on Linux FUSE3 with `--no-open` + `io_uring`, and `ProjectVfs` / `layrfs2` FSKit
//! on macOS) — holding ZERO SQLite write locks (ADR-0002, ADR-0005).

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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostHealthResponse {
    pub pid: u32,
    pub vfs_backend: String,
    pub uring_available: bool,
    pub mounted_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<crate::sync_loop::SyncStatusSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FsMonitorResponse {
    pub token: String,
    pub paths: Vec<String>,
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
    let keys = repo.layer_keys().unwrap_or_default();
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
            if let Some(key) = keys.get(&layer.name) {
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

    match (method, path.as_str()) {
        (Method::GET, "/_host/health") => {
            let resp = HostHealthResponse {
                pid: std::process::id(),
                vfs_backend: state.vfs_backend.clone(),
                uring_available: fuse_uring_available(),
                mounted_lines: state.hub.list_mounted(),
                sync: Some(state.sync.snapshot()),
            };
            json_resp(StatusCode::OK, &resp)
        }
        (Method::POST, "/_host/mount") => {
            let r: MountLineRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let res = tokio::task::spawn_blocking(move || mount_line_blocking(&state, r)).await;
            match res {
                Ok(Ok(())) => json_resp(StatusCode::OK, &serde_json::json!({ "ok": true })),
                Ok(Err(e)) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::POST, "/_host/unmount") => {
            let r: UnmountLineRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let key = hub_key(&r.project, &r.line_name);
            let res = tokio::task::spawn_blocking(move || state.hub.unmount_line(&key)).await;
            match res {
                Ok(Ok(())) => json_resp(StatusCode::OK, &serde_json::json!({ "ok": true })),
                Ok(Err(e)) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::POST, "/_host/checkpoint") => {
            let r: CheckpointRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let key = hub_key(&r.project, &r.line_name);
            let Some(vfs) = state.hub.get_line(&key) else {
                return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted"));
            };
            match vfs.checkpoint(&r.label) {
                Ok(epoch) => json_resp(StatusCode::OK, &CheckpointResponse { epoch }),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::POST, "/_host/rollback") => {
            let r: RollbackRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let key = hub_key(&r.project, &r.line_name);
            let Some(vfs) = state.hub.get_line(&key) else {
                return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted"));
            };
            let target = match r.epoch {
                Some(ep) => ep,
                None => {
                    let eps = vfs.epochs();
                    if let Some(last) = eps.iter().rev().find(|e| e.frozen) {
                        last.epoch_id
                    } else {
                        return err_resp(StatusCode::BAD_REQUEST, "no checkpoints saved on live mount");
                    }
                }
            };
            match state.hub.rollback_line(&key, target) {
                Ok(_invalidated) => json_resp(StatusCode::OK, &CheckpointResponse { epoch: target }),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::POST, "/_host/fork") => {
            let r: ForkLineRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let res = tokio::task::spawn_blocking(move || fork_line_blocking(&state, r)).await;
            match res {
                Ok(Ok(())) => json_resp(StatusCode::OK, &serde_json::json!({ "ok": true })),
                Ok(Err(e)) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::POST, "/_host/switch-base") => {
            let r: SwitchBaseRequest = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            };
            let key = hub_key(&r.project, &r.line_name);
            let Some(vfs) = state.hub.get_line(&key) else {
                return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted"));
            };
            let specs = match resolve_layer_specs(&state.home, &r.project, &r.layer_heads) {
                Ok(s) => s,
                Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            };
            let _ = vfs;
            match state
                .hub
                .switch_base_line(&key, specs, Some(r.baseline_mtime), true)
            {
                Ok(_invalidated) => json_resp(StatusCode::OK, &serde_json::json!({ "ok": true })),
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        (Method::GET, "/_host/overlaps") => {
            let params = parse_query(&query);
            let project = params.get("project").cloned().unwrap_or_default();
            let line = params.get("line").cloned().unwrap_or_default();
            let key = hub_key(&project, &line);
            let raw = state.hub.overlaps_for(&key);
            let mut overlaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let prefix = format!("{project}/");
            for (sibling, paths) in raw {
                let short_sib = sibling.strip_prefix(&prefix).unwrap_or(&sibling).to_string();
                for p in paths {
                    overlaps.entry(p).or_default().push(short_sib.clone());
                }
            }
            json_resp(StatusCode::OK, &OverlapsResponse { overlaps })
        }
        (Method::GET, "/_host/who-else") => {
            let params = parse_query(&query);
            let project = params.get("project").cloned().unwrap_or_default();
            let rel_path = percent_decode(params.get("path").map(String::as_str).unwrap_or(""));
            let prefix = format!("{project}/");
            let covered_lines: Vec<String> = state
                .hub
                .list_mounted()
                .into_iter()
                .filter_map(|k| k.strip_prefix(&prefix).map(ToOwned::to_owned))
                .collect();
            let dirty_lines: Vec<String> = state
                .hub
                .overlap_registry()
                .lines_for_path(&rel_path, None)
                .into_iter()
                .filter_map(|k| k.strip_prefix(&prefix).map(ToOwned::to_owned))
                .collect();
            json_resp(
                StatusCode::OK,
                &WhoElseHostResponse {
                    covered_lines,
                    dirty_lines,
                },
            )
        }
        (Method::GET, "/_host/fsmonitor") => {
            let params = parse_query(&query);
            let project = params.get("project").cloned().unwrap_or_default();
            let line = params.get("line").cloned().unwrap_or_default();
            let token = params.get("token").cloned().unwrap_or_else(|| "0".into());
            let key = hub_key(&project, &line);
            match state.hub.fsmonitor_query_v2(&key, &token) {
                Ok((new_tok, paths)) => {
                    json_resp(StatusCode::OK, &FsMonitorResponse { token: new_tok, paths })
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
            map.insert(k.to_string(), v.to_string());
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

fn mount_line_blocking(state: &VfsHostState, req: MountLineRequest) -> Result<()> {
    let key = hub_key(&req.project, &req.line_name);
    if state.hub.get_line(&key).is_some() {
        return Ok(());
    }

    let pool = ObjectPool::open(state.home.join("objects"))?;
    let layers = resolve_layer_specs(&state.home, &req.project, &req.layer_heads)?;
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
    state.hub.mount_line(key, vfs, mcfg)?;
    Ok(())
}

fn fork_line_blocking(state: &VfsHostState, req: ForkLineRequest) -> Result<()> {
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
    forked.attach_overlap_registry(state.hub.overlap_registry().clone());
    for (rel, target) in &req.dst_managed_links {
        forked.set_managed_link(rel, target)?;
    }
    let mut mcfg = FuseMountConfig::new(&dst_mount);
    mcfg.use_uring = true;
    mcfg.no_open = true;
    state.hub.mount_line(dst_key, forked, mcfg)?;
    Ok(())
}

// =============================================================================
// Client Helpers (used by `layr2` CLI commands when `layr2 host` is running)
// =============================================================================

pub fn load_host_state(home: &Path) -> Option<HostStateFile> {
    let raw = fs::read_to_string(home.join("host.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_host_state(home: &Path, st: &HostStateFile) -> Result<()> {
    fs::write(home.join("host.json"), serde_json::to_vec_pretty(st)?)?;
    Ok(())
}

fn blocking_client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(500))
        .timeout(std::time::Duration::from_secs(10))
        .build()?)
}

pub fn host_health(home: &Path) -> Option<HostHealthResponse> {
    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!("http://{}/_host/health", st.control_addr);
    let resp = cli.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().ok()
}

#[cfg(unix)]
fn fskit_sock_path(home: &Path, project: &str) -> PathBuf {
    home.join("projects").join(project).join("layrfs2.sock")
}

/// Send an HTTP/1.1 JSON request over a local Unix domain socket (`layrfs2.sock`) or
/// App-Sandbox loopback descriptor (`layrfs2.ctl`, mode `0600` bearer token) to control
/// live macOS FSKit `LayrFS2Volume` instances without remounting!
#[cfg(unix)]
fn unix_http_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    sock: &Path,
    method: &str,
    path_and_query: &str,
    body: Option<&Req>,
) -> Option<Resp> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::os::unix::net::UnixStream;
    let payload = match body {
        Some(b) => serde_json::to_vec(b).ok()?,
        None => Vec::new(),
    };
    let resp_bytes = if sock.exists() {
        let mut stream = UnixStream::connect(sock).ok()?;
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
        let req_head = format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(req_head.as_bytes()).ok()?;
        if !payload.is_empty() {
            stream.write_all(&payload).ok()?;
        }
        stream.flush().ok()?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out).ok()?;
        out
    } else {
        let ctl_path = sock.with_extension("ctl");
        let raw = fs::read(&ctl_path).ok()?;
        let info: serde_json::Value = serde_json::from_slice(&raw).ok()?;
        let addr = info.get("addr")?.as_str()?;
        let token = info.get("token")?.as_str()?;
        let mut stream = TcpStream::connect(addr).ok()?;
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
        let req_head = format!(
            "{method} {path_and_query} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(req_head.as_bytes()).ok()?;
        if !payload.is_empty() {
            stream.write_all(&payload).ok()?;
        }
        stream.flush().ok()?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out).ok()?;
        out
    };
    let resp_str = String::from_utf8_lossy(&resp_bytes);
    let (head, body_str) = resp_str.split_once("\r\n\r\n")?;
    let status_line = head.lines().next()?;
    let status_code: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    if !(200..300).contains(&status_code) {
        return None;
    }
    serde_json::from_str(body_str.trim()).ok()
}

pub fn host_try_mount_line(home: &Path, req: &MountLineRequest) -> Result<bool> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, &req.project);
        if sock.exists() {
            let layers_json = build_fskit_layers_json(home, &req.project, &req.layer_heads)?;
            let body = serde_json::json!({
                "line_name": req.line_name,
                "state_dir": req.state_dir,
                "layers_json": layers_json,
                "baseline_mtime": req.baseline_mtime,
                "managed_links": req.managed_links,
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
        if sock.exists() {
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

    let Some(st) = load_host_state(home) else {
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

pub fn host_try_checkpoint(
    home: &Path,
    project: &str,
    line_name: &str,
    label: &str,
) -> Option<u64> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() {
            let body = serde_json::json!({ "line_name": line_name, "label": label });
            if let Some(out) =
                unix_http_json::<_, CheckpointResponse>(&sock, "POST", "/_host/checkpoint", Some(&body))
            {
                return Some(out.epoch);
            }
        }
    }

    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!("http://{}/_host/checkpoint", st.control_addr);
    let resp = cli
        .post(url)
        .json(&CheckpointRequest {
            project: project.to_string(),
            line_name: line_name.to_string(),
            label: label.to_string(),
        })
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let out: CheckpointResponse = resp.json().ok()?;
    Some(out.epoch)
}

pub fn host_try_rollback(
    home: &Path,
    project: &str,
    line_name: &str,
    epoch: Option<u64>,
) -> Option<u64> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() {
            let body = serde_json::json!({ "line_name": line_name, "epoch": epoch });
            if let Some(out) =
                unix_http_json::<_, CheckpointResponse>(&sock, "POST", "/_host/rollback", Some(&body))
            {
                return Some(out.epoch);
            }
        }
    }

    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!("http://{}/_host/rollback", st.control_addr);
    let resp = cli
        .post(url)
        .json(&RollbackRequest {
            project: project.to_string(),
            line_name: line_name.to_string(),
            epoch,
        })
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let out: CheckpointResponse = resp.json().ok()?;
    Some(out.epoch)
}

pub fn host_try_fork(home: &Path, req: &ForkLineRequest) -> Result<bool> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, &req.project);
        if sock.exists() {
            let body = serde_json::json!({
                "src_line": req.src_line,
                "dst_line": req.dst_line,
                "dst_state_dir": req.dst_state_dir,
            });
            if unix_http_json::<_, serde_json::Value>(&sock, "POST", "/_host/fork-line", Some(&body))
                .is_some()
            {
                return Ok(true);
            }
        }
    }

    let Some(st) = load_host_state(home) else {
        return Ok(false);
    };
    if !st.vfs_backend.starts_with("linux-fuse3") {
        return Ok(false);
    }
    let cli = blocking_client()?;
    let url = format!("http://{}/_host/fork", st.control_addr);
    let resp = cli.post(url).json(req).send()?;
    Ok(resp.status().is_success())
}

pub fn host_try_switch_base(
    home: &Path,
    project: &str,
    line_name: &str,
    baseline_mtime: i64,
    layer_heads: BTreeMap<String, String>,
) -> bool {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() {
            if let Ok(layers_json) = build_fskit_layers_json(home, project, &layer_heads) {
                let body = serde_json::json!({
                    "line_name": line_name,
                    "layers_json": layers_json,
                    "baseline_mtime": baseline_mtime,
                    "reset_upper": true,
                });
                if unix_http_json::<_, serde_json::Value>(
                    &sock,
                    "POST",
                    "/_host/switch-base",
                    Some(&body),
                )
                .is_some()
                {
                    return true;
                }
            }
        }
    }

    let Some(st) = load_host_state(home) else {
        return false;
    };
    let Ok(cli) = blocking_client() else {
        return false;
    };
    let url = format!("http://{}/_host/switch-base", st.control_addr);
    cli.post(url)
        .json(&SwitchBaseRequest {
            project: project.to_string(),
            line_name: line_name.to_string(),
            baseline_mtime,
            layer_heads,
        })
        .send()
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

pub fn host_try_overlaps(
    home: &Path,
    project: &str,
    line_name: &str,
) -> Option<BTreeMap<String, Vec<String>>> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() {
            if let Some(out) = unix_http_json::<(), OverlapsResponse>(
                &sock,
                "GET",
                &format!("/_host/overlaps?line={line_name}"),
                None,
            ) {
                return Some(out.overlaps);
            }
        }
    }

    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!(
        "http://{}/_host/overlaps?project={project}&line={line_name}",
        st.control_addr
    );
    let resp = cli.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let out: OverlapsResponse = resp.json().ok()?;
    Some(out.overlaps)
}

/// Query a running LayrFS host for live pre-edit overlap on `rel_path`.
/// Returns a map of `mounted_line_name -> is_dirty_on_rel_path` for lines covered by the host.
pub fn host_try_who_else(
    home: &Path,
    project: &str,
    rel_path: &str,
) -> Option<std::collections::HashMap<String, bool>> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() || sock.with_file_name("layrfs2.ctl").exists() {
            if let Some(out) = unix_http_json::<(), WhoElseHostResponse>(
                &sock,
                "GET",
                &format!("/_host/who-else?path={}", percent_encode(rel_path)),
                None,
            ) {
                let dirty_set: std::collections::HashSet<String> =
                    out.dirty_lines.into_iter().collect();
                let mut map = std::collections::HashMap::new();
                for line in out.covered_lines {
                    let is_dirty = dirty_set.contains(&line);
                    map.insert(line, is_dirty);
                }
                return Some(map);
            }
        }
    }

    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!(
        "http://{}/_host/who-else?project={}&path={}",
        st.control_addr,
        percent_encode(project),
        percent_encode(rel_path)
    );
    let resp = cli.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let out: WhoElseHostResponse = resp.json().ok()?;
    let dirty_set: std::collections::HashSet<String> = out.dirty_lines.into_iter().collect();
    let mut map = std::collections::HashMap::new();
    for line in out.covered_lines {
        let is_dirty = dirty_set.contains(&line);
        map.insert(line, is_dirty);
    }
    Some(map)
}

pub fn host_try_fsmonitor(
    home: &Path,
    project: &str,
    line_name: &str,
    token: &str,
) -> Option<FsMonitorResponse> {
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(home, project);
        if sock.exists() {
            if let Some(out) = unix_http_json::<(), FsMonitorResponse>(
                &sock,
                "GET",
                &format!("/_host/fsmonitor?line={line_name}&token={token}"),
                None,
            ) {
                return Some(out);
            }
        }
    }

    let st = load_host_state(home)?;
    let cli = blocking_client().ok()?;
    let url = format!(
        "http://{}/_host/fsmonitor?project={project}&line={line_name}&token={token}",
        st.control_addr
    );
    let resp = cli.get(url).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().ok()
}

/// Write/update `<home>/projects/<project>/layrfs2-project.json` consumed by `LayrFS2Shim.swift`
/// on macOS 27 when mounting the single per-project FSKit volume (`mount -F -t layrfs2`).
pub fn write_macos_fskit_manifest(home: &Path, req: &MountLineRequest) -> Result<()> {
    let proj_dir = home.join("projects").join(&req.project);
    fs::create_dir_all(&proj_dir)?;
    let manifest_path = proj_dir.join("layrfs2-project.json");
    let mut manifest: serde_json::Value = if manifest_path.is_file() {
        serde_json::from_str(&fs::read_to_string(&manifest_path)?).unwrap_or_else(|_| {
            serde_json::json!({
                "objectsRoot": home.join("objects").to_string_lossy(),
                "baselineMtime": now_unix(),
                "lines": [],
                "runs": [],
            })
        })
    } else {
        serde_json::json!({
            "objectsRoot": home.join("objects").to_string_lossy(),
            "baselineMtime": req.baseline_mtime,
            "lines": [],
            "runs": [],
        })
    };

    let layers_json = build_fskit_layers_json(home, &req.project, &req.layer_heads)?;
    let entry = serde_json::json!({
        "name": req.line_name,
        "dir": req.state_dir,
        "layersJSON": layers_json,
        "baselineMtime": req.baseline_mtime,
    });

    if let Some(arr) = manifest.get_mut("lines").and_then(|v| v.as_array_mut()) {
        arr.retain(|e| e.get("name").and_then(|n| n.as_str()) != Some(req.line_name.as_str()));
        arr.push(entry);
    }
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    Ok(())
}

fn build_fskit_layers_json(
    home: &Path,
    project: &str,
    layer_heads: &BTreeMap<String, String>,
) -> Result<String> {
    let repo = Repo::open(home, project)?;
    let keys = repo.layer_keys().unwrap_or_default();
    let mut specs = Vec::new();
    if let Some(main_oid) = layer_heads.get("main") {
        if let Some(commit) = repo.get_commit(main_oid)? {
            specs.push(serde_json::json!({
                "kind": "git",
                "name": "main",
                "root_tree": commit.tree_id,
                "default_mtime": commit.timestamp,
            }));
        }
    }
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
            specs.push(serde_json::json!({
                "kind": "git",
                "name": layer.name,
                "root_tree": commit.tree_id,
                "default_mtime": commit.timestamp,
            }));
        } else if let Some(key) = keys.get(&layer.name) {
            specs.push(serde_json::json!({
                "kind": "encrypted",
                "name": layer.name,
                "root_tree": commit.tree_id,
                "key_base64": key.to_base64(),
            }));
        } else {
            specs.push(serde_json::json!({
                "kind": "layr",
                "name": layer.name,
                "root_tree": commit.tree_id,
            }));
        }
    }
    Ok(serde_json::to_string(&specs)?)
}
