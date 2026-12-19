//! Blocking Unix-socket HTTP client used by unprivileged runner pods (`layr node mount`,
//! `layr node unmount`, `layr node freeze`, `layr node status`) to talk to `layr-node-daemon`.

use crate::daemon::{
    FreezeRequest, FreezeResponse, LeaseQueryRequest, MountLeaseInfo, MountRequest, MountResponse,
    NodeHealthResponse, UnmountRequest,
};
use crate::engine::{RoLeaseRequest, RoLeaseResponse, RoReleaseRequest};
use anyhow::{anyhow, bail, Context, Result};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_NODE_SOCKET: &str = "/run/layr/api.sock";
pub const DEFAULT_CACHE_NAME: &str = "target-erofs";

fn unix_http_request(
    socket_path: &Path,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>)> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("connect to Layr NodeDaemon at {}", socket_path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let payload = body.unwrap_or(&[]);
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes())?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from NodeDaemon"))?;
    let header_str = std::str::from_utf8(&raw[..split])?;
    let status_line = header_str.lines().next().unwrap_or("");
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(500);
    Ok((code, raw[split + 4..].to_vec()))
}

pub fn node_health(socket_path: &Path) -> Result<NodeHealthResponse> {
    let (code, body) = unix_http_request(socket_path, "GET", "/v1/health", None)?;
    if code != 200 {
        bail!("NodeDaemon /v1/health failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub fn node_mount(socket_path: &Path, req: &MountRequest) -> Result<MountResponse> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/mount", Some(&payload))?;
    if code != 200 {
        bail!("NodeDaemon /v1/mount failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub fn node_unmount(socket_path: &Path, pod_id: &str) -> Result<()> {
    let payload = serde_json::to_vec(&UnmountRequest {
        pod_id: pod_id.to_string(),
    })?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/unmount", Some(&payload))?;
    if code != 200 {
        bail!("NodeDaemon /v1/unmount failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(())
}

pub fn node_freeze(socket_path: &Path, req: &FreezeRequest) -> Result<FreezeResponse> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/freeze", Some(&payload))?;
    if code != 200 {
        bail!("NodeDaemon /v1/freeze failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub fn node_leases(socket_path: &Path) -> Result<Vec<MountLeaseInfo>> {
    let (code, body) = unix_http_request(socket_path, "GET", "/v1/leases", None)?;
    if code != 200 {
        bail!("NodeDaemon /v1/leases failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub fn node_lease_info(socket_path: &Path, req: &LeaseQueryRequest) -> Result<Option<MountLeaseInfo>> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/lease-info", Some(&payload))?;
    if code == 404 {
        return Ok(None);
    }
    if code != 200 {
        bail!("NodeDaemon /v1/lease-info failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(Some(serde_json::from_slice(&body)?))
}

pub fn node_ro_acquire(socket_path: &Path, req: &RoLeaseRequest) -> Result<RoLeaseResponse> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/ro-acquire", Some(&payload))?;
    if code != 200 {
        bail!("NodeDaemon /v1/ro-acquire failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(serde_json::from_slice(&body)?)
}

pub fn node_ro_release(socket_path: &Path, req: &RoReleaseRequest) -> Result<()> {
    let payload = serde_json::to_vec(req)?;
    let (code, body) = unix_http_request(socket_path, "POST", "/v1/ro-release", Some(&payload))?;
    if code != 200 {
        bail!("NodeDaemon /v1/ro-release failed ({code}): {}", String::from_utf8_lossy(&body));
    }
    Ok(())
}
