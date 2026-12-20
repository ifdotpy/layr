//! Blocking Unix-socket HTTP client used by unprivileged runner pods (`layr node mount`,
//! `layr node unmount`, `layr node freeze`, `layr node status`) to talk to `layr-node-daemon`.

use crate::daemon::{
    FreezeRequest, FreezeResponse, LeaseQueryRequest, MountLeaseInfo, MountRequest, MountResponse,
    NodeHealthResponse, UnmountRequest,
};
use crate::engine::{RoLeaseRequest, RoLeaseResponse, RoReleaseRequest};
use anyhow::{bail, Context, Result};
use layr_objects::fsutil::http1_exchange;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_NODE_SOCKET: &str = "/run/layr/api.sock";
pub const DEFAULT_CACHE_NAME: &str = "target-erofs";

fn unix_http_raw(socket_path: &Path, method: &str, path: &str, body: Option<&[u8]>) -> Result<(u16, Vec<u8>)> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connect to Layr NodeDaemon at {}", socket_path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    Ok(http1_exchange(&mut stream, method, path, None, body.unwrap_or(&[]), false)?)
}

fn unix_http_request(socket_path: &Path, method: &str, path: &str, body: Option<&[u8]>) -> Result<Vec<u8>> {
    let (code, resp) = unix_http_raw(socket_path, method, path, body)?;
    if code != 200 {
        bail!("NodeDaemon {path} failed ({code}): {}", String::from_utf8_lossy(&resp));
    }
    Ok(resp)
}

pub fn node_health(socket_path: &Path) -> Result<NodeHealthResponse> {
    Ok(serde_json::from_slice(&unix_http_request(socket_path, "GET", "/v1/health", None)?)?)
}

pub fn node_mount(socket_path: &Path, req: &MountRequest) -> Result<MountResponse> {
    Ok(serde_json::from_slice(&unix_http_request(socket_path, "POST", "/v1/mount", Some(&serde_json::to_vec(req)?))?)?)
}

pub fn node_unmount(socket_path: &Path, pod_id: &str) -> Result<()> {
    let payload = serde_json::to_vec(&UnmountRequest { pod_id: pod_id.to_string() })?;
    let _ = unix_http_request(socket_path, "POST", "/v1/unmount", Some(&payload))?;
    Ok(())
}

pub fn node_freeze(socket_path: &Path, req: &FreezeRequest) -> Result<FreezeResponse> {
    Ok(serde_json::from_slice(&unix_http_request(socket_path, "POST", "/v1/freeze", Some(&serde_json::to_vec(req)?))?)?)
}

pub fn node_leases(socket_path: &Path) -> Result<Vec<MountLeaseInfo>> {
    Ok(serde_json::from_slice(&unix_http_request(socket_path, "GET", "/v1/leases", None)?)?)
}

pub fn node_lease_info(socket_path: &Path, req: &LeaseQueryRequest) -> Result<Option<MountLeaseInfo>> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_raw(socket_path, "POST", "/v1/lease-info", Some(&payload))?;
    if code == 404 { return Ok(None); }
    if code != 200 { bail!("NodeDaemon /v1/lease-info failed ({code}): {}", String::from_utf8_lossy(&body)); }
    Ok(Some(serde_json::from_slice(&body)?))
}

pub fn node_ro_acquire(socket_path: &Path, req: &RoLeaseRequest) -> Result<RoLeaseResponse> {
    Ok(serde_json::from_slice(&unix_http_request(socket_path, "POST", "/v1/ro-acquire", Some(&serde_json::to_vec(req)?))?)?)
}

pub fn node_ro_release(socket_path: &Path, req: &RoReleaseRequest) -> Result<()> {
    let _ = unix_http_request(socket_path, "POST", "/v1/ro-release", Some(&serde_json::to_vec(req)?))?;
    Ok(())
}
