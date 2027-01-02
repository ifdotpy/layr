//! Thin OS VFS Host Controller (`layr2 host`) bridging CLI commands to live LayrFS mounts
//! (`FuseHub` on Linux FUSE3 with `io_uring`, and `ProjectVfs` / `layrfs2` FSKit
//! on macOS) — holding ZERO SQLite write locks (ADR-0002, ADR-0005).

pub mod recovery;

use crate::{
    context::open_lock_file,
    sync_loop::{SyncCoordinator, SyncStatusSnapshot},
};
use Detach::*;
use Ordering::*;
use anyhow::{Context, Result, anyhow, bail};
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use layr_core::Repo;
use layr_core::now_unix;
#[cfg(unix)]
use layr_objects::fsutil::http1_exchange;
use layr_objects::{
    GitOid, ObjectId, ObjectPool,
    fsutil::{parse_query, percent_encode},
};
use layr_vfs_core::{
    LayerSpec, LineConfig, LineVfs, OverlapRegistry, TreeCache, WritePolicy,
    overlap::{collect_line_overlaps, collect_line_who_else},
};
use layr_vfs_fuse::{FuseHub, FuseMountConfig, UnmountStatus, fuse_uring_available};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, from_slice, from_str, from_value, json, to_string, to_vec, to_vec_pretty};
use std::fs::File;
use std::fs::create_dir_all;
use std::process::id;
use std::result::Result as StdResult;
#[cfg(not(unix))]
use std::net::SocketAddr;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};
#[cfg(not(unix))]
use tokio::net::TcpListener;
use tokio::{sync::oneshot, task::spawn_blocking};

macro_rules! dto {
    ($($(#[$meta:meta])* $vis:vis struct $name:ident { $($body:tt)* })*) => {
        $(#[derive(Clone, Debug, Serialize, Deserialize)] $(#[$meta])* $vis struct $name { $($body)* })*
    };
}

dto! {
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
    pub struct UnmountLineRequest {
        pub project: String,
        pub line_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub expected_token: Option<String>,
    }
    pub struct RecoverLineRequest {
        pub project: String,
        pub line_name: String,
    }
    pub struct CheckpointRequest {
        pub project: String,
        pub line_name: String,
        pub label: String,
    }
    pub struct RollbackRequest {
        pub project: String,
        pub line_name: String,
        pub epoch: Option<u64>,
    }
    pub struct ForkLineRequest {
        pub project: String,
        pub src_line: String,
        pub dst_line: String,
        pub dst_mount_point: String,
        pub dst_state_dir: String,
        #[serde(default)]
        pub dst_managed_links: BTreeMap<String, String>,
    }
    pub struct SwitchBaseRequest {
        pub project: String,
        pub line_name: String,
        pub baseline_mtime: i64,
        #[serde(default)]
        pub keep_baseline: bool,
        pub layer_heads: BTreeMap<String, String>,
        #[serde(default = "default_true")]
        pub reset_upper: bool,
        #[serde(default)]
        pub clear_paths: Vec<String>,
    }
    pub struct HostHealthResponse {
        #[serde(default)]
        pub version: Option<String>,
        pub pid: u32,
        pub vfs_backend: String,
        pub uring_available: bool,
        pub mounted_lines: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub sync: Option<SyncStatusSnapshot>,
        #[serde(default)]
        pub partial_switch_base: bool,
        #[serde(default)]
        pub checked_unmount: bool,
        #[serde(default)]
        pub trash_reaper: bool,
    }
    pub struct CheckpointResponse {
        pub epoch: u64,
    }
    pub struct FsMonitorResponse {
        pub token: String,
        pub paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub dirty_paths: Option<Vec<String>>,
        /// The root tree of each lower layer that `dirty_paths` differ from. Older hosts omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lower: Option<BTreeMap<String, String>>,
        /// The host lists every file open for writing in `paths` and `dirty_paths`, so an unflushed
        /// write through a shared mapping is never missed. Older hosts omit it.
        #[serde(default)]
        pub tracks_writable_opens: bool,
        /// The host tracks every completed/flushed write, create, truncate, rename, and unlink without
        /// intercepting `open(O_RDONLY)`/`close()` (fast macOS FSKit mode). Pre-2.20.5 hosts set neither.
        #[serde(default)]
        pub write_dirty_tracking: bool,
    }
    pub struct WhoElseHostResponse {
        /// Host lists open writable files in dirty candidates.
        #[serde(default)]
        pub tracks_writable_opens: bool,
        /// Host tracks every flushed write and metadata mutation without open/close hooks.
        #[serde(default)]
        pub write_dirty_tracking: bool,
        /// Mounted lines of this project covered by the live VFS host.
        pub covered_lines: Vec<String>,
        /// Subset of `covered_lines` that touched the queried path: candidates, not confirmed changes.
        pub dirty_lines: Vec<String>,
        /// Lower tree IDs per covered line so callers verify the mounted view matches line heads.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub lower_by_line: BTreeMap<String, BTreeMap<String, String>>,
    }
}

impl HostStateFile {
    pub fn for_this_process(listen_addr: String, control_addr: String, vfs_backend: String) -> Self {
        Self {
            predecessor: None,
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            autoupdate_interval_secs: None,
            recovery_errors: Default::default(),
            pid: id(),
            listen_addr,
            control_addr,
            vfs_backend,
            uring_available: fuse_uring_available(),
            started_at: now_unix(),
        }
    }

    pub fn is_linux_fuse3(&self) -> bool {
        self.vfs_backend.starts_with("linux-fuse3")
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchBaseStatus {
    Switched,
    NotMounted,
    UnsupportedHost,
    Failed,
}

/// Why a live line reads every file when its host's lists cannot be trusted.
#[cfg(target_os = "macos")]
const UPDATE_HOST: &str = "update Layr.app and remount the project";
#[cfg(not(target_os = "macos"))]
const UPDATE_HOST: &str = "update layr and restart `layr host`";

impl FsMonitorResponse {
    pub fn has_live_dirty_tracking(&self) -> bool {
        self.tracks_writable_opens || self.write_dirty_tracking
    }

    pub fn require_writable_open_tracking(&self) -> Result<()> {
        if !self.has_live_dirty_tracking() {
            bail!("the LayrFS host does not track files open for writing; {UPDATE_HOST}");
        }
        Ok(())
    }

    /// The host's lower trees and dirty paths, or why they do not say what changed.
    pub fn live_lower(self) -> StdResult<(BTreeMap<String, String>, Vec<String>), String> {
        self.require_writable_open_tracking().map_err(|e| e.to_string())?;
        match (self.lower, self.dirty_paths) {
            (Some(lower), Some(dirty)) => Ok((lower, dirty)),
            _ => Err(format!("the LayrFS host reports no lower trees; {UPDATE_HOST}")),
        }
    }

    /// The token and the paths changed since the asked token, when the host's list is complete.
    pub fn git_changes(self) -> Option<(String, Vec<String>)> {
        self.has_live_dirty_tracking().then_some((self.token, self.paths))
    }
}

impl WhoElseHostResponse {
    fn has_live_dirty_tracking(&self) -> bool {
        self.tracks_writable_opens || self.write_dirty_tracking
    }
}

fn hub_key(project: &str, line_name: &str) -> String {
    format!("{project}/{line_name}")
}

fn project_dir(home: &Path, project: &str) -> PathBuf {
    home.join("projects").join(project)
}

/// Build stacked `LayerSpec` list for a project's `layer_heads` (`main` first, then encrypted private layers).
pub fn resolve_layer_specs(home: &Path, project: &str, layer_heads: &BTreeMap<String, String>) -> Result<Vec<LayerSpec>> {
    let repo = Repo::open(home, project)?;
    let keys = repo.all_layer_keys().unwrap_or_default();
    let git_spec = |name: String, c: &layr_core::CommitRecord| -> Result<LayerSpec> {
        Ok(LayerSpec::git(name, GitOid::from_hex(&c.tree_id)?, c.timestamp))
    };
    let mut specs = vec![];
    if let Some(main_oid) = layer_heads.get("main")
        && let Some(commit) = repo.get_commit(main_oid)?
    {
        specs.push(git_spec("main".into(), &commit)?);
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
            specs.push(git_spec(layer.name, &commit)?);
        } else {
            let tree_id = ObjectId::from_hex(&commit.tree_id)?;
            if let Some(ks) = keys.get(&layer.name)
                && let Some(key) = ks
                    .iter()
                    .find(|k| repo.pool.get_private_object(k, &layer.name, "tree", &tree_id).is_ok())
                    .or_else(|| ks.first())
            {
                specs.push(LayerSpec::encrypted(layer.name, tree_id, key.clone()));
            } else {
                specs.push(LayerSpec::layr(layer.name, tree_id));
            }
        }
    }
    Ok(specs)
}

/// Dedicated OS-thread signal for `<project>/.layr-trash` reaping (avoids renicing Tokio workers).
#[derive(Default)]
pub struct TrashReaperSignal {
    woken: Mutex<bool>,
    cvar: Condvar,
    stop: AtomicBool,
    active: AtomicBool,
}

impl TrashReaperSignal {
    pub fn is_active(&self) -> bool {
        self.active.load(Acquire)
    }

    pub fn notify(&self) {
        *self.woken.lock().unwrap() = true;
        self.cvar.notify_one();
    }

    fn shutdown(&self) {
        let _g = self.woken.lock().unwrap();
        self.stop.store(true, Release);
        self.cvar.notify_all();
    }
}

/// Shared state held in-memory by the thin `layr2 host` control server (ZERO SQLite write locks!).
pub struct VfsHostState {
    pub home: PathBuf,
    pub hub: Arc<FuseHub>,
    pub vfs_backend: String,
    pub sync: Arc<SyncCoordinator>,
    pub trash_reaper: Arc<TrashReaperSignal>,
}

impl VfsHostState {
    pub fn new(home: PathBuf) -> Self {
        let hub = Arc::new(FuseHub::new(Arc::new(TreeCache::new()), Arc::new(OverlapRegistry::new())));
        let sync = Arc::new(SyncCoordinator::new(home.clone()));
        sync.attach_overlap_registry(hub.overlap_registry());
        let vfs_backend =
            if cfg!(target_os = "linux") && Path::new("/dev/fuse").exists() && layr_vfs_fuse::fuse_direct_io_mmap_available() {
                if fuse_uring_available() { "linux-fuse3-uring" } else { "linux-fuse3-devfuse" }
            } else if cfg!(target_os = "macos") {
                "macos-fskit"
            } else {
                "materialized"
            }
            .into();
        Self { home, hub, vfs_backend, sync, trash_reaper: Arc::default() }
    }
}

#[cfg(target_os = "linux")]
fn lower_reaper_thread_priority() {
    // SAFETY: runs once on the dedicated `trash-reaper` OS thread (per-thread nice/ioprio on Linux).
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3 << 13;
        libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, IOPRIO_CLASS_IDLE);
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_reaper_thread_priority() {}

fn reap_unreachable_caches(home: &Path, stop: &AtomicBool) {
    for proj in Repo::list_projects(home).unwrap_or_default() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if let Ok(Some(repo)) = Repo::open_for_sweep(home, &proj, "trash reaper") {
            let _ = layr_cache::CacheManager::gc_unreachable(&repo, false);
        }
    }
}

fn trash_reaper_interval() -> Option<Duration> {
    match env::var("LAYR_REAPER_INTERVAL_SECS").ok().and_then(|s| s.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(Duration::from_secs(5)),
    }
}

#[cfg(unix)]
pub fn host_control_socket_path(home: &Path, pid: u32) -> PathBuf {
    layr_objects::fsutil::short_uds_path(home, &format!("host-{pid}.sock"), "layr-host")
}

/// Bind and run the local-only VFS host control server:
/// - On Unix: a `0600` Unix domain socket (`host-<pid>.sock`) with `SO_PEERCRED`/`getpeereid`
///   peer-UID verification on every connection (closing unauthenticated `127.0.0.1` local access).
/// - On Windows: loopback TCP (`127.0.0.1:0`).
pub async fn bind_host_control_server(state: Arc<VfsHostState>) -> Result<(String, oneshot::Sender<()>)> {
    let (tx, mut rx) = oneshot::channel::<()>();

    // Dedicated low-priority OS thread draining `<project>/.layr-trash/*` (never touches Tokio
    // worker threads and cancels cleanly without blocking host shutdown).
    let (r_home, r_sig) = (state.home.clone(), state.trash_reaper.clone());
    let reaper_interval = trash_reaper_interval();
    state.trash_reaper.active.store(true, Release);
    if thread::Builder::new()
        .name("trash-reaper".into())
        .spawn(move || {
            let _guard = std::mem::DropGuard::new(r_sig.clone(), |s| s.active.store(false, Release));
            lower_reaper_thread_priority();
            let mut failed = HashSet::new();
            loop {
                let mut woken = r_sig.woken.lock().unwrap();
                if !*woken && !r_sig.stop.load(Acquire) {
                    woken = match reaper_interval {
                        Some(d) => r_sig.cvar.wait_timeout(woken, d).unwrap().0,
                        None => r_sig.cvar.wait(woken).unwrap(),
                    };
                }
                if r_sig.stop.load(Acquire) {
                    break;
                }
                let was_woken = *woken;
                if was_woken {
                    *woken = false;
                    failed.clear();
                }
                drop(woken);
                let _ = Repo::sweep_all_projects_trash(&r_home, Some(&r_sig.stop), Some(&mut failed));
                if was_woken && !r_sig.stop.load(Ordering::Acquire) {
                    reap_unreachable_caches(&r_home, &r_sig.stop);
                }
            }
        })
        .is_err()
    {
        state.trash_reaper.active.store(false, Release);
    }

    #[cfg(unix)]
    let local_addr = {
        use std::os::unix::{fs::PermissionsExt, io::AsRawFd};
        let sock = host_control_socket_path(&state.home, id());
        if let Some(p) = sock.parent() {
            create_dir_all(p)?;
        }
        let _ = fs::remove_file(&sock);
        let bind_err = || format!("bind layr host control UDS {}", sock.display());
        #[cfg(target_os = "linux")]
        let listener = {
            let s = tokio::net::UnixSocket::new_stream().context("create layr host control UDS")?;
            s.set_permissions(tokio::net::unix::Permissions::from_mode(0o600)).context("set 0600 on host control UDS")?;
            s.bind(&sock).with_context(bind_err)?;
            s.listen(128).with_context(|| format!("listen layr host control UDS {}", sock.display()))?
        };
        #[cfg(not(target_os = "linux"))]
        let listener = tokio::net::UnixListener::bind(&sock).with_context(bind_err)?;
        let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
        let uid = unsafe { libc::geteuid() };
        let addr_str = sock.to_string_lossy().into_owned();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => {
                        state.trash_reaper.shutdown();
                        let _ = state.hub.unmount_all();
                        break;
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        if !layr_objects::fsutil::unix_peer_uid_matches(stream.as_raw_fd(), uid) {
                            continue;
                        }
                        let st = state.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let st = st.clone();
                                async move { Ok::<_, !>(handle_control_req(st, req).await) }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
            let _ = fs::remove_file(&sock);
        });
        addr_str
    };

    #[cfg(not(unix))]
    let local_addr = {
        let listener = TcpListener::bind("127.0.0.1:0").await.context("bind layr2 host control server on 127.0.0.1:0")?;
        let addr_str = listener.local_addr()?.to_string();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => {
                        state.trash_reaper.shutdown();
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
                                async move { Ok::<_, !>(handle_control_req(st, req).await) }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });
        addr_str
    };

    Ok((local_addr, tx))
}

fn json_resp<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let payload = to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder().status(status).header("content-type", "application/json").body(Full::new(Bytes::from(payload))).unwrap()
}

fn ok_resp<T: Serialize>(body: &T) -> Response<Full<Bytes>> {
    json_resp(StatusCode::OK, body)
}

fn err_resp(status: StatusCode, msg: impl ToString) -> Response<Full<Bytes>> {
    json_resp(status, &json!({ "error": msg.to_string() }))
}

fn ok_or_500<T: Serialize, E: fmt::Display>(res: StdResult<T, E>) -> Response<Full<Bytes>> {
    match res {
        Ok(v) => ok_resp(&v),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    spawn_blocking(f).await.map_err(anyhow::Error::from)?
}

async fn blocking_ok(f: impl FnOnce() -> Result<()> + Send + 'static) -> Response<Full<Bytes>> {
    ok_or_500(blocking(f).await.map(|()| json!({ "ok": true })))
}

fn project_mounted_lines(hub: &FuseHub, project: &str) -> Vec<(String, Arc<LineVfs>)> {
    let prefix = format!("{project}/");
    hub.list_mounted().into_iter().filter_map(|k| k.strip_prefix(&prefix).map(ToOwned::to_owned).zip(hub.get_line(&k))).collect()
}

async fn handle_control_req(state: Arc<VfsHostState>, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
    };
    let params = (!query.is_empty()).then(|| parse_query(&query));
    let param = |k: &str| params.as_ref().and_then(|m| m.get(k)).map_or("", String::as_str);

    macro_rules! body_json {
        ($ty:ty) => {
            match from_slice::<$ty>(&body_bytes) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::BAD_REQUEST, e),
            }
        };
    }
    macro_rules! mounted_vfs {
        ($project:expr, $line:expr) => {{
            let key = hub_key($project, $line);
            match state.hub.get_line(&key) {
                Some(vfs) => (key, vfs),
                None => return err_resp(StatusCode::NOT_FOUND, format!("line '{key}' not mounted")),
            }
        }};
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/_host/health") => ok_resp(&HostHealthResponse {
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            pid: id(),
            vfs_backend: state.vfs_backend.clone(),
            uring_available: fuse_uring_available(),
            mounted_lines: state.hub.list_mounted(),
            sync: Some(state.sync.snapshot()),
            partial_switch_base: true,
            checked_unmount: true,
            trash_reaper: state.trash_reaper.is_active(),
        }),
        ("POST", "/_host/mount") => {
            let r = body_json!(MountLineRequest);
            blocking_ok(move || mount_line_blocking(&state, r, None)).await
        }
        ("POST", "/_host/unmount") => {
            let r = body_json!(UnmountLineRequest);
            let key = hub_key(&r.project, &r.line_name);
            let line = r.line_name.clone();
            match blocking(move || {
                let _gate = lock_mount_gate(&state.home)?;
                state.hub.unmount_line_checked(&key, r.expected_token.as_deref())
            })
            .await
            {
                Ok(UnmountStatus::Detached { token_checked }) => ok_resp(&json!({ "ok": true, "token_checked": token_checked })),
                Ok(UnmountStatus::NotMounted) => err_resp(StatusCode::NOT_FOUND, format!("line '{line}' not mounted")),
                Ok(UnmountStatus::Stale) => {
                    err_resp(StatusCode::CONFLICT, format!("line '{line}' changed concurrently while closing"))
                }
                Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        ("POST", "/_host/recover") => {
            let r = body_json!(RecoverLineRequest);
            blocking_ok(move || recovery::recover_line(&state, &Repo::open(&state.home, &r.project)?, &r.line_name, true)).await
        }
        ("POST", "/_host/reap") => {
            if !state.trash_reaper.is_active() {
                return err_resp(StatusCode::SERVICE_UNAVAILABLE, "trash reaper inactive");
            }
            state.trash_reaper.notify();
            ok_resp(&json!({ "ok": true }))
        }
        ("POST", "/_host/checkpoint") => {
            let r = body_json!(CheckpointRequest);
            let (_, vfs) = mounted_vfs!(&r.project, &r.line_name);
            ok_or_500(vfs.checkpoint(&r.label).map(|epoch| CheckpointResponse { epoch }))
        }
        ("POST", "/_host/rollback") => {
            let r = body_json!(RollbackRequest);
            let (key, vfs) = mounted_vfs!(&r.project, &r.line_name);
            let Some(target) = r.epoch.or_else(|| vfs.epochs().iter().rev().find(|e| e.frozen).map(|e| e.epoch_id)) else {
                return err_resp(StatusCode::BAD_REQUEST, "no checkpoints saved on live mount");
            };
            ok_or_500(state.hub.rollback_line(&key, target).map(|_| CheckpointResponse { epoch: target }))
        }
        ("POST", "/_host/fork") => {
            let r = body_json!(ForkLineRequest);
            blocking_ok(move || fork_line_blocking(&state, r)).await
        }
        ("POST", "/_host/switch-base") => {
            let r = body_json!(SwitchBaseRequest);
            let (key, vfs) = mounted_vfs!(&r.project, &r.line_name);
            let baseline = (!r.keep_baseline).then_some(r.baseline_mtime);
            ok_or_500(
                resolve_layer_specs(&state.home, &r.project, &r.layer_heads)
                    .and_then(|specs| state.hub.switch_base_line(&key, specs, baseline, r.reset_upper, &r.clear_paths))
                    .and_then(|_| recovery::save_baseline(&vfs))
                    .map(|_| json!({ "ok": true })),
            )
        }
        ("GET", "/_host/overlaps") => {
            let (project, line) = (param("project"), param("line"));
            if line.is_empty() {
                return err_resp(StatusCode::BAD_REQUEST, "missing line");
            }
            let siblings = project_mounted_lines(&state.hub, project).into_iter().filter(|(n, _)| n != line).collect();
            let overlaps = collect_line_overlaps(state.hub.get_line(&hub_key(project, line)).as_deref(), siblings);
            ok_resp(&json!({ "overlaps": overlaps }))
        }
        ("GET", "/_host/who-else") => {
            let (covered_lines, dirty_lines, lower_by_line) =
                collect_line_who_else(project_mounted_lines(&state.hub, param("project")), param("path"));
            ok_resp(&WhoElseHostResponse {
                covered_lines,
                dirty_lines,
                lower_by_line,
                tracks_writable_opens: true,
                write_dirty_tracking: true,
            })
        }
        ("GET", "/_host/fsmonitor") => {
            let key = hub_key(param("project"), param("line"));
            let token = match param("token") {
                "" => "0",
                t => t,
            };
            match state.hub.fsmonitor_query_v2(&key, token) {
                Ok((new_tok, paths)) => {
                    let (lower, dirty_paths) = state.hub.get_line(&key).map(|v| v.dirty_against_lower()).unzip();
                    ok_resp(&FsMonitorResponse {
                        token: new_tok,
                        paths,
                        dirty_paths,
                        lower,
                        tracks_writable_opens: true,
                        write_dirty_tracking: true,
                    })
                }
                Err(e) => err_resp(StatusCode::NOT_FOUND, e),
            }
        }
        _ => err_resp(StatusCode::NOT_FOUND, format!("unknown control route {path}")),
    }
}

pub fn mount_gate(home: &Path) -> Result<File> {
    Ok(open_lock_file(&home.join("host.mounts.lock"))?)
}

fn lock_mount_gate(home: &Path) -> Result<File> {
    let g = mount_gate(home)?;
    g.lock_shared()?;
    Ok(g)
}

fn is_draining_predecessor(home: &Path) -> bool {
    load_host_state(home).is_some_and(|s| s.predecessor.is_some_and(|p| p.pid == id()))
}

fn apply_links_and_mount(
    state: &VfsHostState,
    key: String,
    vfs: Arc<LineVfs>,
    mount_point: &Path,
    links: &BTreeMap<String, String>,
    use_uring: bool,
    recovery_inode: Option<u64>,
) -> Result<()> {
    for (rel, target) in links {
        vfs.set_managed_link(rel, target)?;
    }
    let mut mcfg = FuseMountConfig::new(mount_point);
    mcfg.use_uring = use_uring;
    recovery::mount(state, key, vfs, mcfg, recovery_inode)
}

fn mount_line_blocking(state: &VfsHostState, req: MountLineRequest, recovery_inode: Option<u64>) -> Result<()> {
    let _gate = lock_mount_gate(&state.home)?;
    let key = hub_key(&req.project, &req.line_name);
    // A client may have read the former endpoint just before publication.
    if recovery_inode.is_none() && is_draining_predecessor(&state.home) {
        if !host_try_mount_line(&state.home, &req)? {
            bail!("successor declined mount");
        }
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
    let (state_dir, mount_point) = (PathBuf::from(&req.state_dir), PathBuf::from(&req.mount_point));
    create_dir_all(&state_dir)?;
    create_dir_all(&mount_point)?;

    let cfg = LineConfig::new(key.clone(), &state_dir, pool, state.hub.tree_cache().clone(), layers, req.baseline_mtime)
        .with_write_policy(req.write_policy)
        .with_mount_path(&mount_point);
    let vfs = Arc::new(LineVfs::open(cfg)?);
    apply_links_and_mount(state, key, vfs, &mount_point, &req.managed_links, req.use_uring, recovery_inode)
}

fn fork_line_blocking(state: &VfsHostState, req: ForkLineRequest) -> Result<()> {
    let _gate = lock_mount_gate(&state.home)?;
    let (src_key, dst_key) = (hub_key(&req.project, &req.src_line), hub_key(&req.project, &req.dst_line));
    let src_vfs = state.hub.get_line(&src_key).ok_or_else(|| anyhow!("source line '{src_key}' is not live-mounted"))?;
    let (dst_state_dir, dst_mount) = (PathBuf::from(&req.dst_state_dir), PathBuf::from(&req.dst_mount_point));
    create_dir_all(&dst_state_dir)?;
    create_dir_all(&dst_mount)?;

    let forked = Arc::new(src_vfs.fork_state(&dst_state_dir, dst_key.clone())?);
    forked.set_mount_path(&dst_mount);
    // Only the source host can snapshot dirty state. During handoff let the
    // successor open the child's journal, so the fork doesn't extend the drain.
    if is_draining_predecessor(&state.home) {
        let line = Repo::open(&state.home, &req.project)?.get_line(&req.src_line)?.context("missing fork source")?;
        let mount = MountLineRequest {
            project: req.project,
            line_name: req.dst_line,
            mount_point: req.dst_mount_point,
            state_dir: req.dst_state_dir,
            baseline_mtime: forked.baseline_mtime(),
            write_policy: forked.write_policy(),
            managed_links: req.dst_managed_links,
            layer_heads: line.layer_heads,
            use_uring: true,
        };
        forked.unmount();
        drop(forked);
        if !host_try_mount_line(&state.home, &mount)? {
            bail!("successor declined fork");
        }
        return Ok(());
    }
    apply_links_and_mount(state, dst_key, forked, &dst_mount, &req.dst_managed_links, true, None)
}

// =============================================================================
// Client Helpers (used by `layr2` CLI commands when `layr2 host` is running)
// =============================================================================

pub fn load_host_state(home: &Path) -> Option<HostStateFile> {
    let raw = fs::read_to_string(home.join("host.json")).ok()?;
    from_str(&raw).ok()
}

pub fn save_host_state(home: &Path, st: &HostStateFile) -> Result<()> {
    write_file_atomic(&home.join("host.json"), &to_vec_pretty(st)?)
}

struct HostControlResp {
    status: StatusCode,
    body: Vec<u8>,
}

impl HostControlResp {
    fn status(&self) -> StatusCode {
        self.status
    }
    fn text(self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.body).into_owned())
    }
    fn json<T: DeserializeOwned>(self) -> Result<T> {
        Ok(from_slice(&self.body)?)
    }
}

#[derive(Debug)]
struct HostControlError(std::io::Error);
impl HostControlError {
    fn is_connect(&self) -> bool {
        use std::io::ErrorKind::*;
        matches!(self.0.kind(), ConnectionRefused | NotFound | NotConnected)
    }
    fn is_timeout(&self) -> bool {
        use std::io::ErrorKind::*;
        matches!(self.0.kind(), TimedOut | WouldBlock)
    }
}
impl fmt::Display for HostControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for HostControlError {}

fn has_control_endpoint(st: &HostStateFile) -> bool {
    #[cfg(unix)]
    {
        Path::new(&st.control_addr).is_absolute()
    }
    #[cfg(not(unix))]
    {
        st.control_addr.parse::<SocketAddr>().is_ok_and(|a| a.ip().is_loopback())
    }
}

fn host_control_exchange(
    addr: &str,
    method: &str,
    path_and_query: &str,
    payload: &[u8],
) -> StdResult<HostControlResp, HostControlError> {
    #[cfg(unix)]
    {
        use std::io::{Error, ErrorKind};
        use std::os::unix::{fs::MetadataExt, io::AsRawFd, net::UnixStream};
        let sock = Path::new(addr);
        if !sock.is_absolute() {
            return Err(HostControlError(Error::new(ErrorKind::PermissionDenied, format!("non-UDS control '{addr}'"))));
        }
        let uid = unsafe { libc::geteuid() };
        let meta = fs::symlink_metadata(sock).map_err(HostControlError)?;
        if meta.uid() != uid {
            return Err(HostControlError(Error::new(ErrorKind::PermissionDenied, "host control socket owned by another UID")));
        }
        let mut s = UnixStream::connect(sock).map_err(HostControlError)?;
        if !layr_objects::fsutil::unix_peer_uid_matches(s.as_raw_fd(), uid) {
            return Err(HostControlError(Error::new(ErrorKind::PermissionDenied, "host control peer UID mismatch")));
        }
        let timeout = Duration::from_secs(10);
        let _ = (s.set_read_timeout(Some(timeout)), s.set_write_timeout(Some(timeout)));
        let (code, body) = http1_exchange(&mut s, method, path_and_query, None, payload, false).map_err(HostControlError)?;
        Ok(HostControlResp { status: StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), body })
    }
    #[cfg(not(unix))]
    {
        let client = layr_net::LocalLoopbackClient::new(Duration::from_millis(500), Duration::from_secs(10))
            .map_err(|e| HostControlError(std::io::Error::other(e)))?;
        let (code, body) = client
            .exchange_raw(method, addr, path_and_query, None, payload, false)
            .map_err(|e| {
                let kind = if e.is_connect() {
                    std::io::ErrorKind::ConnectionRefused
                } else if e.is_timeout() {
                    std::io::ErrorKind::TimedOut
                } else {
                    std::io::ErrorKind::Other
                };
                HostControlError(std::io::Error::new(kind, e))
            })?;
        Ok(HostControlResp { status: StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), body })
    }
}

fn host_control_post_json<B: Serialize + ?Sized>(
    addr: &str,
    path: &str,
    body: &B,
) -> StdResult<HostControlResp, HostControlError> {
    let payload = to_vec(body).map_err(|e| HostControlError(std::io::Error::other(e)))?;
    host_control_exchange(addr, "POST", path, &payload)
}

fn line_owner(home: &Path, project: &str, line: &str) -> Option<HostStateFile> {
    let mut st = load_host_state(home)?;
    if let Some(old) = st.predecessor.take()
        && health_at(&old).is_some_and(|h| h.mounted_lines.contains(&hub_key(project, line)))
    {
        return Some(*old);
    }
    Some(st)
}

pub fn host_health(home: &Path) -> Option<HostHealthResponse> {
    health_at(&load_host_state(home)?)
}

pub fn health_at(st: &HostStateFile) -> Option<HostHealthResponse> {
    if !has_control_endpoint(st) {
        return None;
    }
    host_get_json(st, "/_host/health").filter(|h: &HostHealthResponse| h.pid == st.pid)
}

#[cfg(unix)]
fn fskit_sock_path(home: &Path, project: &str) -> PathBuf {
    project_dir(home, project).join("layrfs2.sock")
}

/// The project's FSKit control socket, when its volume (or a leftover of it) left one.
#[cfg(unix)]
pub fn fskit_control(home: &Path, project: &str) -> Option<PathBuf> {
    let sock = fskit_sock_path(home, project);
    (sock.exists() || sock.with_extension("ctl").exists()).then_some(sock)
}

pub fn has_live_vfs_control(home: &Path, project: &str) -> bool {
    #[cfg(not(unix))]
    let _ = project;
    #[cfg(unix)]
    if fskit_control(home, project).is_some() {
        return true;
    }
    load_host_state(home).is_some_and(|st| st.is_linux_fuse3())
}

/// Send an HTTP/1.1 JSON request over a local Unix domain socket (`layrfs2.sock`) or
/// App-Sandbox loopback descriptor (`layrfs2.ctl`, mode `0600` bearer token) to control
/// live macOS FSKit `LayrFS2Volume` instances without remounting!
#[cfg(unix)]
fn unix_http_raw(sock: &Path, method: &str, path_and_query: &str, payload: &[u8]) -> Option<(u16, Vec<u8>)> {
    use std::os::unix::net::UnixStream;
    let timeout = Duration::from_secs(5);
    if sock.exists() {
        let mut s = UnixStream::connect(sock).ok()?;
        let _ = (s.set_read_timeout(Some(timeout)), s.set_write_timeout(Some(timeout)));
        http1_exchange(&mut s, method, path_and_query, None, payload, true).ok()
    } else {
        let info: Value = from_slice(&fs::read(sock.with_extension("ctl")).ok()?).ok()?;
        let client = layr_net::http_client::LocalLoopbackClient::new(timeout, timeout).ok()?;
        client.exchange_raw(method, info["addr"].as_str()?, path_and_query, info["token"].as_str(), payload, true).ok()
    }
}

#[cfg(unix)]
fn unix_http_status_json<Req: Serialize, Resp: DeserializeOwned>(
    sock: &Path,
    method: &str,
    path_and_query: &str,
    body: Option<&Req>,
) -> Option<(u16, Option<Resp>)> {
    let payload = match body {
        Some(b) => to_vec(b).ok()?,
        None => vec![],
    };
    let (status_code, raw_body) = unix_http_raw(sock, method, path_and_query, &payload)?;
    let parsed = (200..300).contains(&status_code).then(|| from_slice(&raw_body).ok()).flatten();
    Some((status_code, parsed))
}

/// The daemon can run on a Mac without any mounted FSKit volume. Only use
/// the actual ProjectVfs volume and its control endpoint as a live workspace.
pub fn fskit_volume(repo: &Repo) -> Result<Option<PathBuf>> {
    let Some(root) = mounted_fskit_root(&repo.project_dir)? else {
        return Ok(None);
    };
    let health = fskit_try_json::<(), Value>(&repo.home, &repo.project, "GET", "/_host/health", None)
        .context("FSKit volume is mounted but its control service is unavailable")?;
    if health["persistent_line_policy"] != true {
        bail!("update the LayrFS extension and remount this project before creating live lines");
    }
    Ok(Some(root))
}

fn mounted_fskit_root(project_dir: &Path) -> Result<Option<PathBuf>> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::OsStr, io::Error, mem::size_of, os::unix::ffi::OsStrExt, ptr::null_mut};
        let project = project_dir.canonicalize()?;
        let bytes = |s: &[libc::c_char]| s.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect::<Vec<_>>();
        let count = unsafe { libc::getfsstat(null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(Error::last_os_error().into());
        }
        let mut mounts = Vec::<libc::statfs>::with_capacity(count as usize + 8);
        let len = (mounts.capacity() * size_of::<libc::statfs>()).try_into()?;
        // SAFETY: getfsstat initializes at most len bytes of complete statfs entries.
        let n = unsafe { libc::getfsstat(mounts.as_mut_ptr(), len, libc::MNT_NOWAIT) };
        if n < 0 {
            return Err(Error::last_os_error().into());
        }
        unsafe { mounts.set_len((n as usize).min(mounts.capacity())) };
        for m in mounts {
            let from = bytes(&m.f_mntfromname);
            let source = if from.starts_with(b"file://") {
                let Some(path) = layr_net::http_client::file_url_to_path(&String::from_utf8_lossy(&from)) else {
                    continue;
                };
                path
            } else {
                PathBuf::from(OsStr::from_bytes(&from))
            };
            if !source.is_absolute() || source.canonicalize().ok().as_ref() != Some(&project) {
                continue;
            }
            return Ok(Some(PathBuf::from(OsStr::from_bytes(&bytes(&m.f_mntonname)))));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = project_dir;
    Ok(None)
}

/// FSKit owns its line directory. Never create an empty stand-in on the host.
pub fn mount_fskit(home: &Path, req: &mut MountLineRequest, source: Option<&str>) -> Result<()> {
    let (route, body) = if let Some(src) = source {
        (
            "/_host/fork-line",
            json!({
                "src_line": src, "dst_line": req.line_name, "dst_state_dir": req.state_dir,
                "managed_links": req.managed_links,
            }),
        )
    } else {
        (
            "/_host/add-line",
            json!({
                "line_name": req.line_name, "state_dir": req.state_dir,
                "layers_json": build_fskit_layers_json(home, &req.project, &req.layer_heads)?,
                "baseline_mtime": req.baseline_mtime, "managed_links": req.managed_links,
                "write_policy": req.write_policy,
            }),
        )
    };
    let reply: Value = fskit_try_json(home, &req.project, "POST", route, Some(&body)).context("FSKit line creation failed")?;
    if source.is_some() {
        req.write_policy = from_value(reply["write_policy"].clone())?;
        req.baseline_mtime = reply["baseline_mtime"].as_i64().context("missing fork baseline")?;
    }
    Ok(())
}

fn host_post_fuse_ok(st: Option<HostStateFile>, path: &str, body: &impl Serialize, what: &str) -> Result<bool> {
    let Some(st) = st.filter(HostStateFile::is_linux_fuse3) else {
        return Ok(false);
    };
    let resp = host_control_post_json(&st.control_addr, path, body)?;
    if !resp.status().is_success() {
        bail!("{what} ({}): {}", resp.status(), resp.text().unwrap_or_default());
    }
    Ok(true)
}

pub fn host_try_mount_line(home: &Path, req: &MountLineRequest) -> Result<bool> {
    host_post_fuse_ok(load_host_state(home), "/_host/mount", req, "host mount failed")
}

pub fn host_try_unmount_line(home: &Path, project: &str, line_name: &str) -> Result<bool> {
    Ok(matches!(host_unmount_checked(home, project, line_name, None)?, Unchecked | Checked))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Detach {
    Absent,
    Unchecked,
    Checked,
    Stale,
}

fn map_detach_reply(line_name: &str, status: u16, body: Option<&Value>) -> Result<Detach> {
    match (status, body) {
        (200, Some(v)) if v["ok"] == true => Ok(if v["token_checked"] == true { Checked } else { Unchecked }),
        (404, _) => Ok(Absent),
        (409, _) => Ok(Stale),
        _ => {
            let detail = body.and_then(|v| v["error"].as_str()).unwrap_or("unmount failed");
            bail!("could not safely detach LayrFS line '{line_name}': {detail}")
        }
    }
}

fn reconcile_timeout_health(mounted_lines: Option<&[String]>, key: &str, line_name: &str) -> Result<Detach> {
    let Some(lines) = mounted_lines else {
        bail!("layr host stopped responding while unmounting '{line_name}'");
    };
    if lines.iter().any(|k| k == key) {
        bail!("layr host timed out unmounting '{line_name}'; it is still mounted, retry");
    }
    // Absence from `mounted_lines` after a timeout does not prove our token-checked request
    // performed the unmount (a concurrent unchecked detach or shutdown could have removed it).
    // Fail closed by reporting `Unchecked` so non-forced close refuses without verification.
    Ok(Unchecked)
}

pub fn host_unmount_checked(home: &Path, project: &str, line_name: &str, expected_token: Option<&str>) -> Result<Detach> {
    use Detach::*;
    #[cfg(unix)]
    {
        let pdir = project_dir(home, project);
        if let Some(sock) = fskit_control(home, project) {
            let body = json!({ "line_name": line_name, "expected_token": expected_token });
            return match unix_http_status_json::<_, Value>(&sock, "POST", "/_host/remove-line", Some(&body)) {
                Some((code, v)) => map_detach_reply(line_name, code, v.as_ref()),
                None if expected_token.is_none() && mounted_fskit_root(&pdir)?.is_none() => Ok(Absent),
                None => bail!("could not safely detach FSKit line '{line_name}', check for concurrent writes and retry"),
            };
        }
        if mounted_fskit_root(&pdir)?.is_some() {
            bail!("cannot reach the mounted FSKit project to detach '{line_name}'");
        }
    }
    let Some(st) = line_owner(home, project, line_name).filter(HostStateFile::is_linux_fuse3) else {
        return Ok(Absent);
    };
    let Some(health) = health_at(&st) else {
        return Ok(Absent);
    };
    let payload = UnmountLineRequest {
        project: project.into(),
        line_name: line_name.into(),
        expected_token: expected_token.map(str::to_owned),
    };
    if !health.checked_unmount {
        if expected_token.is_some() {
            bail!("running layr host does not support checked unmount; restart `layr host` or pass --force");
        }
        // Preserve legacy forced-close semantics against an older host (500 on absent line).
        return Ok(if host_control_post_json(&st.control_addr, "/_host/unmount", &payload).is_ok_and(|r| r.status().is_success()) {
            Unchecked
        } else {
            Absent
        });
    }
    let resp = match host_control_post_json(&st.control_addr, "/_host/unmount", &payload) {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Ok(Absent),
        Err(e) if e.is_timeout() => {
            let key = hub_key(project, line_name);
            let h = health_at(&st);
            return reconcile_timeout_health(h.as_ref().map(|h| h.mounted_lines.as_slice()), &key, line_name);
        }
        Err(e) => bail!("failed to reach layr host to unmount '{line_name}': {e}"),
    };
    let status = resp.status().as_u16();
    map_detach_reply(line_name, status, resp.json::<Value>().ok().as_ref())
}

/// Ask a running Linux FUSE3 host to strictly recover (remount) an offline line before close.
pub fn host_try_recover_line(home: &Path, project: &str, line_name: &str) -> Result<bool> {
    let Some(st) = load_host_state(home).filter(HostStateFile::is_linux_fuse3).filter(|s| health_at(s).is_some()) else {
        return Ok(false);
    };
    let resp = match host_control_post_json(
        &st.control_addr,
        "/_host/recover",
        &RecoverLineRequest { project: project.into(), line_name: line_name.into() },
    ) {
        Ok(r) => r,
        Err(e) if e.is_connect() => return Ok(false),
        Err(e) => bail!("failed to reach layr host to recover '{line_name}': {e}"),
    };
    if resp.status().is_success() {
        return Ok(true);
    }
    if resp.status() == StatusCode::NOT_FOUND {
        return Ok(false);
    }
    let detail = resp
        .json::<Value>()
        .ok()
        .and_then(|v| v["error"].as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "recovery failed".into());
    bail!("could not recover offline LayrFS line '{line_name}': {detail}");
}

/// Best-effort wake of the host's dedicated trash reaper; returns true when the host accepted it.
pub fn host_notify_reap(home: &Path) -> bool {
    let Some(st) = load_host_state(home) else {
        return false;
    };
    has_control_endpoint(&st)
        && host_control_exchange(&st.control_addr, "POST", "/_host/reap", &[]).is_ok_and(|r| r.status().is_success())
}

/// Drain `<project>/.layr-trash` asynchronously via the live host reaper, or a detached
/// `layr sys sweep --trash-only` worker when no reaper-capable host is running.
pub fn trigger_trash_reap(home: &Path) {
    if host_notify_reap(home) {
        return;
    }
    let Ok(mut cmd) = layr_objects::fsutil::layr_self_cmd() else {
        return;
    };
    cmd.arg("--home")
        .arg(home)
        .args(["sys", "sweep", "--trash-only"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if home.is_dir() {
        cmd.current_dir(home);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // Reap asynchronously so long-lived callers (e.g. `layr mcp serve`) never accumulate zombies,
    // while short-lived CLI processes exit immediately and let init/subreaper reap the worker.
    if let Ok(mut child) = cmd.spawn() {
        let _ = thread::Builder::new().name("layr-trash-reap".into()).spawn(move || {
            let _ = child.wait();
        });
    }
}

fn fskit_try_json<Req: Serialize, Resp: DeserializeOwned>(
    home: &Path,
    project: &str,
    method: &str,
    path_and_query: &str,
    body: Option<&Req>,
) -> Option<Resp> {
    #[cfg(unix)]
    if let Some(sock) = fskit_control(home, project) {
        return unix_http_status_json(&sock, method, path_and_query, body)?.1;
    }
    #[cfg(not(unix))]
    let _ = (home, project, method, path_and_query, body);
    None
}

fn host_get_json<Resp: DeserializeOwned>(st: &HostStateFile, path_and_query: &str) -> Option<Resp> {
    let resp = host_control_exchange(&st.control_addr, "GET", path_and_query, &[]).ok()?;
    resp.status().is_success().then(|| resp.json().ok()).flatten()
}

fn host_post_json<Req: Serialize, Resp: DeserializeOwned>(st: &HostStateFile, path: &str, body: &Req) -> Option<Resp> {
    let resp = host_control_post_json(&st.control_addr, path, body).ok()?;
    resp.status().is_success().then(|| resp.json().ok()).flatten()
}

fn fskit_or_host_epoch<Req: Serialize>(
    home: &Path,
    project: &str,
    line_name: &str,
    path: &str,
    fskit_body: &Value,
    host_body: &Req,
) -> Option<u64> {
    if let Some(out) = fskit_try_json::<_, CheckpointResponse>(home, project, "POST", path, Some(fskit_body)) {
        return Some(out.epoch);
    }
    host_post_json::<_, CheckpointResponse>(&line_owner(home, project, line_name)?, path, host_body).map(|o| o.epoch)
}

pub fn host_try_checkpoint(home: &Path, project: &str, line_name: &str, label: &str) -> Option<u64> {
    fskit_or_host_epoch(
        home,
        project,
        line_name,
        "/_host/checkpoint",
        &json!({ "line_name": line_name, "label": label }),
        &CheckpointRequest { project: project.into(), line_name: line_name.into(), label: label.into() },
    )
}

pub fn host_try_rollback(home: &Path, project: &str, line_name: &str, epoch: Option<u64>) -> Option<u64> {
    fskit_or_host_epoch(
        home,
        project,
        line_name,
        "/_host/rollback",
        &json!({ "line_name": line_name, "epoch": epoch }),
        &RollbackRequest { project: project.into(), line_name: line_name.into(), epoch },
    )
}

pub fn host_try_fork(home: &Path, req: &ForkLineRequest) -> Result<bool> {
    host_post_fuse_ok(line_owner(home, &req.project, &req.src_line), "/_host/fork", req, "host fork failed")
}

fn lock_fskit_manifest(home: &Path, project: &str) -> Result<(PathBuf, File)> {
    let proj_dir = project_dir(home, project);
    create_dir_all(&proj_dir)?;
    let lock = open_lock_file(&proj_dir.join("layrfs2-project.json.lock"))?;
    lock.lock()?;
    Ok((proj_dir.join("layrfs2-project.json"), lock))
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, bytes, "fskit", Some(0o600), true)
}

fn edit_fskit_lines<T>(
    home: &Path,
    project: &str,
    edit: impl FnOnce(&mut Vec<Value>) -> Result<bool>,
    commit: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (path, _lock) = lock_fskit_manifest(home, project)?;
    let original = fs::read(&path)?;
    let mut manifest: Value = from_slice(&original)?;
    let lines = manifest["lines"].as_array_mut().context("invalid FSKit manifest")?;
    if !edit(lines)? {
        return commit();
    }
    write_file_atomic(&path, &to_vec_pretty(&manifest)?)?;
    // Keep the manifest lock through the metadata change and its rollback.
    match commit() {
        Ok(val) => Ok(val),
        Err(e) => {
            write_file_atomic(&path, &original).with_context(|| format!("failed to restore FSKit manifest after {e}"))?;
            Err(e)
        }
    }
}

#[cfg(unix)]
fn update_macos_fskit_manifest_heads(
    home: &Path,
    project: &str,
    line_name: &str,
    baseline_mtime: Option<i64>,
    layers: &str,
) -> Result<()> {
    edit_fskit_lines(
        home,
        project,
        |lines| {
            let entry = lines.iter_mut().find(|e| e["name"] == line_name).context("missing FSKit line")?;
            let mut config: Value = from_str(entry["layersJSON"].as_str().context("missing FSKit layers")?)?;
            // A restricted line wraps its layers and policy in the same payload.
            // Preserve the policy when changing the base, including on remount.
            if config.is_object() {
                config["layers"] = from_str(layers)?;
            } else {
                config = from_str(layers)?;
            }
            entry["layersJSON"] = config.to_string().into();
            if let Some(bm) = baseline_mtime {
                entry["baselineMtime"] = bm.into();
            }
            Ok(true)
        },
        || Ok(()),
    )
}

pub fn delete_with_fskit_manifest(repo: &Repo, line_name: &str, force: bool) -> Result<()> {
    let delete = || repo.delete_checked_line(line_name, force);
    if !repo.project_dir.join("layrfs2-project.json").try_exists()? {
        return delete();
    }
    edit_fskit_lines(
        &repo.home,
        &repo.project,
        |lines| {
            let before = lines.len();
            lines.retain(|e| e["name"] != line_name);
            Ok(lines.len() != before)
        },
        delete,
    )
}

pub fn host_try_switch_base(
    home: &Path,
    project: &str,
    line_name: &str,
    baseline_mtime: Option<i64>,
    layer_heads: BTreeMap<String, String>,
    reset_upper: bool,
    clear_paths: Vec<String>,
) -> SwitchBaseStatus {
    use SwitchBaseStatus::*;
    #[cfg(unix)]
    {
        if let Some(sock) = fskit_control(home, project) {
            let mut effective_bm = baseline_mtime;
            if !reset_upper || effective_bm.is_none() {
                match unix_http_status_json::<(), Value>(&sock, "GET", "/_host/health", None) {
                    Some((200..300, Some(v))) if !reset_upper && v["partial_switch_base"] != true => return UnsupportedHost,
                    Some((200..300, Some(v))) => {
                        if effective_bm.is_none() && v["keep_baseline"] != true {
                            effective_bm = Some(now_unix());
                        }
                    }
                    Some((200..300, None)) if !reset_upper => return UnsupportedHost,
                    Some((200..300, None)) => effective_bm = effective_bm.or_else(|| Some(now_unix())),
                    _ => return Failed,
                }
            }
            let Ok(layers_json) = build_fskit_layers_json(home, project, &layer_heads) else {
                return Failed;
            };
            let body = json!({
                "line_name": line_name, "layers_json": layers_json, "baseline_mtime": effective_bm,
                "reset_upper": reset_upper, "clear_paths": clear_paths,
            });
            return match unix_http_status_json::<_, Value>(&sock, "POST", "/_host/switch-base", Some(&body)) {
                Some((200..300, reply)) => {
                    let manifest_bm = reply.and_then(|v| v["baseline_mtime"].as_i64()).or(effective_bm);
                    if update_macos_fskit_manifest_heads(home, project, line_name, manifest_bm, &layers_json).is_ok() {
                        Switched
                    } else {
                        Failed
                    }
                }
                Some((404, _)) => NotMounted,
                _ => Failed,
            };
        }
    }
    let Some(st) = line_owner(home, project, line_name) else {
        return NotMounted;
    };
    if !reset_upper {
        match health_at(&st) {
            Some(h) if h.partial_switch_base => {}
            Some(_) => return UnsupportedHost,
            None => return Failed,
        }
    }
    match host_control_post_json(
        &st.control_addr,
        "/_host/switch-base",
        &SwitchBaseRequest {
            project: project.into(),
            line_name: line_name.into(),
            baseline_mtime: baseline_mtime.unwrap_or_else(now_unix),
            keep_baseline: baseline_mtime.is_none(),
            layer_heads,
            reset_upper,
            clear_paths,
        },
    ) {
        Ok(r) if r.status().is_success() => Switched,
        Ok(r) if r.status() == StatusCode::NOT_FOUND => NotMounted,
        _ => Failed,
    }
}

/// Query a running LayrFS host for live pre-edit overlap on `rel_path`.
/// Returns a map of `mounted_line_name -> is_dirty_on_rel_path` for lines covered by the host.
#[cfg(all(test, unix))]
pub fn host_try_who_else(home: &Path, project: &str, rel_path: &str) -> Option<HashMap<String, bool>> {
    let out = host_try_who_else_raw(home, project, rel_path)?;
    let dirty_set: HashSet<_> = out.dirty_lines.into_iter().collect();
    Some(out.covered_lines.into_iter().map(|line| (line.clone(), dirty_set.contains(&line))).collect())
}

pub fn host_try_who_else_verified(repo: &Repo, rel_path: &str) -> Option<HashMap<String, bool>> {
    let out = host_try_who_else_raw(&repo.home, &repo.project, rel_path)?;
    let dirty_set: HashSet<_> = out.dirty_lines.into_iter().collect();
    let mut map = HashMap::new();
    for line in out.covered_lines {
        let Some(lower) = out.lower_by_line.get(&line) else {
            continue;
        };
        let Ok(Some(lr)) = repo.get_line(&line) else {
            continue;
        };
        if repo.line_head_trees(&lr).ok().as_ref() != Some(lower) {
            continue;
        }
        map.insert(line.clone(), dirty_set.contains(&line));
    }
    Some(map)
}

fn host_try_who_else_raw(home: &Path, project: &str, rel_path: &str) -> Option<WhoElseHostResponse> {
    let ep = percent_encode(rel_path);
    fskit_try_json::<(), _>(home, project, "GET", &format!("/_host/who-else?path={ep}"), None)
        .or_else(|| {
            let st = load_host_state(home)?;
            let url = format!("/_host/who-else?project={}&path={ep}", percent_encode(project));
            let mut out: WhoElseHostResponse = host_get_json(&st, &url)?;
            if let Some(old) = st.predecessor
                && let Some(previous) = host_get_json::<WhoElseHostResponse>(&old, &url)
                && previous.has_live_dirty_tracking()
            {
                out.covered_lines.extend(previous.covered_lines);
                out.dirty_lines.extend(previous.dirty_lines);
                out.lower_by_line.extend(previous.lower_by_line);
            }
            Some(out)
        })
        .filter(|out| out.has_live_dirty_tracking())
}

/// A crashed extension may leave a socket behind. Only fall back to the
/// offline journal when there is no mounted volume.
pub fn fskit_monitor(repo: &Repo, line: &str) -> Result<Option<FsMonitorResponse>> {
    #[cfg(not(unix))]
    let _ = (repo, line);
    #[cfg(unix)]
    {
        let sock = fskit_sock_path(&repo.home, &repo.project);
        if sock.try_exists()? || sock.with_extension("ctl").try_exists()? {
            let query = format!("/_host/fsmonitor?line={}&token=0", percent_encode(line));
            match unix_http_status_json::<(), FsMonitorResponse>(&sock, "GET", &query, None) {
                Some((200, Some(fm))) => return Ok(Some(fm)),
                Some((404, _)) => return Ok(None),
                None => {}
                _ => bail!("cannot verify FSKit line '{line}', check that the volume is reachable"),
            }
        }
        if mounted_fskit_root(&repo.project_dir)?.is_some() {
            bail!("cannot verify FSKit line '{line}', check that the volume is reachable");
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, Deserialize)]
pub struct LiveDirty {
    pub lower: BTreeMap<String, String>,
    pub dirty_paths: Vec<String>,
}

#[derive(Deserialize)]
struct LiveDirtyResponse {
    lines: BTreeMap<String, LiveDirty>,
    #[serde(default)]
    tracks_writable_opens: bool,
    #[serde(default)]
    write_dirty_tracking: bool,
}

/// The lower trees and dirty paths of every line the project's FSKit volume serves, in one
/// request. `None` when the project has no FSKit volume, or its extension predates live dirty
/// tracking.
pub fn fskit_live_dirty_all(home: &Path, project: &str) -> Option<BTreeMap<String, LiveDirty>> {
    fskit_try_json::<(), LiveDirtyResponse>(home, project, "GET", "/_host/live-dirty", None)
        .filter(|r| r.tracks_writable_opens || r.write_dirty_tracking)
        .map(|r| r.lines)
}

pub fn host_try_fsmonitor(home: &Path, project: &str, line_name: &str, token: &str) -> Option<FsMonitorResponse> {
    let (ep, el, et) = (percent_encode(project), percent_encode(line_name), percent_encode(token));
    fskit_try_json::<(), _>(home, project, "GET", &format!("/_host/fsmonitor?line={el}&token={et}"), None).or_else(|| {
        host_get_json(&line_owner(home, project, line_name)?, &format!("/_host/fsmonitor?project={ep}&line={el}&token={et}"))
    })
}

/// Write/update `<home>/projects/<project>/layrfs2-project.json` consumed by `LayrFS2Shim.swift`
/// on macOS 27 when mounting the single per-project FSKit volume (`mount -F -t layrfs <project_dir> <mnt>`;
/// `layrfs` is the extension's `FSShortName`, and `mount` lists the volume with that type).
#[cfg(any(target_os = "macos", all(test, unix)))]
pub fn ensure_fskit_manifest(repo: &Repo) -> Result<()> {
    let (path, _lock) = lock_fskit_manifest(&repo.home, &repo.project)?;
    if !path.try_exists()? {
        let empty = json!({ "objectsRoot": repo.home.join("objects"), "lines": [], "runs": [] });
        write_file_atomic(&path, &to_vec_pretty(&empty)?)?;
    }
    Ok(())
}

fn line_layers_json(layers: &str, policy: &WritePolicy) -> Result<String> {
    if policy.is_unrestricted() {
        return Ok(layers.to_owned());
    }
    let layers: Value = from_str(layers)?;
    Ok(json!({ "layers": layers, "write_policy": policy }).to_string())
}

pub fn write_macos_fskit_manifest(home: &Path, req: &MountLineRequest, register: impl FnOnce() -> Result<()>) -> Result<()> {
    let layers = build_fskit_layers_json(home, &req.project, &req.layer_heads)?;
    edit_fskit_lines(
        home,
        &req.project,
        |lines| {
            if lines.iter().any(|entry| entry["name"] == req.line_name) {
                bail!("FSKit manifest already contains line '{}'", req.line_name);
            }
            lines.push(json!({
                "name": req.line_name, "dir": req.state_dir,
                "layersJSON": line_layers_json(&layers, &req.write_policy)?,
                // The journal owns managed links, including user removals.
                "baselineMtime": req.baseline_mtime,
            }));
            Ok(true)
        },
        register,
    )
}

fn build_fskit_layers_json(home: &Path, project: &str, layer_heads: &BTreeMap<String, String>) -> Result<String> {
    use layr_vfs_core::LayerSource::*;
    let specs: Vec<Value> = resolve_layer_specs(home, project, layer_heads)?
        .into_iter()
        .map(|spec| match spec.source {
            GitTree { root_tree, default_mtime } => json!({
                "kind": "git", "name": spec.name, "root_tree": root_tree.to_hex(), "default_mtime": default_mtime,
            }),
            EncryptedTree { root_tree, key, .. } => json!({
                "kind": "encrypted", "name": spec.name, "root_tree": root_tree.to_hex(), "key_base64": key.to_base64(),
            }),
            LayrTree { root_tree } => json!({
                "kind": "layr", "name": spec.name, "root_tree": root_tree.to_hex(),
            }),
        })
        .collect();
    Ok(to_string(&specs)?)
}

#[cfg(all(test, unix))]
mod fskit_tests;

#[cfg(test)]
mod detach_unit_tests {
    use super::*;

    #[test]
    fn map_detach_reply_returns_stale_on_409() {
        assert_eq!(map_detach_reply("l", 409, None).unwrap(), Detach::Stale);
        assert_eq!(map_detach_reply("l", 404, None).unwrap(), Detach::Absent);
        assert_eq!(
            map_detach_reply("l", 200, Some(&serde_json::json!({ "ok": true, "token_checked": true }))).unwrap(),
            Detach::Checked
        );
    }

    #[test]
    fn reconcile_timeout_health_handles_all_outcomes() {
        let mounted = vec!["p/a".to_owned()];
        let empty: Vec<String> = Vec::new();
        assert_eq!(reconcile_timeout_health(Some(&empty), "p/a", "a").unwrap(), Detach::Unchecked);
        assert!(reconcile_timeout_health(Some(&mounted), "p/a", "a").unwrap_err().to_string().contains("still mounted"));
        assert!(reconcile_timeout_health(None, "p/a", "a").unwrap_err().to_string().contains("stopped responding"));
    }
}
