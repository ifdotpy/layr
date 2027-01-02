//! Blocking Unix-socket HTTP client used by unprivileged runner pods (`layr node mount`,
//! `layr node unmount`, `layr node freeze`, `layr node status`) to talk to `layr-node-daemon`.

use crate::daemon::{
    FreezeRequest, FreezeResponse, LeaseQueryRequest, MountLeaseInfo, MountRequest, MountResponse, NodeHealthResponse,
    UnmountRequest,
};
use crate::engine::{RoLeaseRequest, RoLeaseResponse, RoReleaseRequest};
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail};
#[cfg(unix)]
use layr_objects::fsutil::http1_exchange;
use layr_objects::fsutil::lossy;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::from_slice;
use std::path::Path;
#[cfg(unix)]
use std::{os::unix::net::UnixStream, time::Duration};

pub const DEFAULT_NODE_SOCKET: &str = "/run/layr/api.sock";
pub const DEFAULT_CACHE_NAME: &str = "target-erofs";

#[cfg(unix)]
fn unix_http_raw(socket_path: &Path, method: &str, path: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>)> {
    #[expect(clippy::disallowed_methods)]
    let mut stream =
        UnixStream::connect(socket_path).with_context(|| format!("connect to Layr NodeDaemon at {}", socket_path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    Ok(http1_exchange(&mut stream, method, path, None, body.unwrap_or(&[]), false)?)
}

#[cfg(not(unix))]
fn unix_http_raw(_socket_path: &Path, _method: &str, _path: &str, _body: Option<&[u8]>) -> Result<(u16, Vec<u8>)> {
    bail!("NodeDaemon Unix socket client is unsupported on this OS")
}

fn ok_body(path: &str, (code, resp): (u16, Vec<u8>)) -> Result<Vec<u8>> {
    if code != 200 {
        bail!("NodeDaemon {path} failed ({code}): {}", lossy(&resp));
    }
    Ok(resp)
}

fn node_get<T: DeserializeOwned>(socket_path: &Path, path: &str) -> Result<T> {
    Ok(from_slice(&ok_body(path, unix_http_raw(socket_path, "GET", path, None)?)?)?)
}

fn node_post(socket_path: &Path, path: &str, req: &impl Serialize) -> Result<Vec<u8>> {
    ok_body(path, unix_http_raw(socket_path, "POST", path, Some(&serde_json::to_vec(req)?))?)
}

fn node_post_json<T: DeserializeOwned>(socket_path: &Path, path: &str, req: &impl Serialize) -> Result<T> {
    Ok(from_slice(&node_post(socket_path, path, req)?)?)
}

pub fn node_health(socket_path: &Path) -> Result<NodeHealthResponse> {
    node_get(socket_path, "/v1/health")
}
pub fn node_leases(socket_path: &Path) -> Result<Vec<MountLeaseInfo>> {
    node_get(socket_path, "/v1/leases")
}
pub fn node_mount(socket_path: &Path, req: &MountRequest) -> Result<MountResponse> {
    node_post_json(socket_path, "/v1/mount", req)
}
pub fn node_unmount(socket_path: &Path, pod_id: &str) -> Result<()> {
    node_post(socket_path, "/v1/unmount", &UnmountRequest { pod_id: pod_id.to_string() }).map(drop)
}
pub fn node_freeze(socket_path: &Path, req: &FreezeRequest) -> Result<FreezeResponse> {
    node_post_json(socket_path, "/v1/freeze", req)
}
pub fn node_lease_info(socket_path: &Path, req: &LeaseQueryRequest) -> Result<Option<MountLeaseInfo>> {
    let path = "/v1/lease-info";
    let reply = unix_http_raw(socket_path, "POST", path, Some(&serde_json::to_vec(req)?))?;
    Ok(if reply.0 == 404 { None } else { Some(from_slice(&ok_body(path, reply)?)?) })
}
pub fn node_ro_acquire(socket_path: &Path, req: &RoLeaseRequest) -> Result<RoLeaseResponse> {
    node_post_json(socket_path, "/v1/ro-acquire", req)
}
pub fn node_ro_release(socket_path: &Path, req: &RoReleaseRequest) -> Result<()> {
    node_post(socket_path, "/v1/ro-release", req).map(drop)
}
