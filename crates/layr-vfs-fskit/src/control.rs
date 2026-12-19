//! Zero-Tokio local Unix-socket HTTP/1.1 control server for `layr-vfs-fskit`.
//!
//! Binds `<project_dir>/layrfs2.sock` (mode `0600`) on a lightweight background
//! thread using `std::os::unix::net::UnixListener` + `libc::poll` + a self-pipe
//! wakeup fd so `stop()` / `layr_vfs_project_close()` shuts down instantly with
//! zero polling and removes the socket file cleanly.

use crate::{parse_layers_json, parse_layers_value, ProjectState};
use layr_vfs_core::{LayerSpec, LineConfig, LineVfs, VfsError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

enum ControlListener {
    Unix(UnixListener),
    Tcp { listener: TcpListener, token: String },
}

impl ControlListener {
    fn raw_fd(&self) -> RawFd {
        match self {
            Self::Unix(l) => l.as_raw_fd(),
            Self::Tcp { listener, .. } => listener.as_raw_fd(),
        }
    }
}

fn generate_hex_token() -> String {
    let mut buf = [0u8; 32];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn cleanup_control_files(sock_path: &Path, ctl_path: Option<&Path>) {
    if fs::symlink_metadata(sock_path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = fs::remove_file(sock_path);
    }
    if let Some(ctl) = ctl_path {
        let _ = fs::remove_file(ctl);
    }
}

fn io_errno(e: &std::io::Error) -> libc::c_int {
    -e.raw_os_error().unwrap_or(libc::EIO)
}

pub(crate) struct ControlServer {
    sock_path: PathBuf,
    ctl_path: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    wake_write_fd: RawFd,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    pub(crate) fn start(state: Arc<ProjectState>, sock_path: PathBuf) -> Result<Self, libc::c_int> {
        // Remove stale socket file if present, refusing to clobber non-socket files.
        match fs::symlink_metadata(&sock_path) {
            Ok(meta) => {
                if meta.file_type().is_socket() {
                    fs::remove_file(&sock_path).map_err(|e| io_errno(&e))?;
                } else {
                    return Err(-libc::EEXIST);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_errno(&e)),
        }

        let (listener, ctl_path) = match UnixListener::bind(&sock_path) {
            Ok(ul) => {
                let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
                if let Err(e) = ul.set_nonblocking(true) {
                    let _ = fs::remove_file(&sock_path);
                    return Err(io_errno(&e));
                }
                (ControlListener::Unix(ul), None)
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM) | Some(libc::EACCES))
                || e.kind() == std::io::ErrorKind::InvalidInput => {
                // Inside macOS App Sandbox (FSKit .appex), binding AF_UNIX outside the sandbox
                // container returns EPERM; fall back to loopback TCP with a 0600 bearer-token
                // descriptor file (`<project>/layrfs2.ctl`).
                let tl = TcpListener::bind("127.0.0.1:0").map_err(|e| io_errno(&e))?;
                let addr = tl.local_addr().map_err(|e| io_errno(&e))?;
                tl.set_nonblocking(true).map_err(|e| io_errno(&e))?;
                let token = generate_hex_token();
                let ctl = sock_path.with_extension("ctl");
                let bytes = serde_json::to_vec(&serde_json::json!({ "addr": addr.to_string(), "token": token }))
                    .unwrap_or_default();
                fs::write(&ctl, &bytes).map_err(|e| io_errno(&e))?;
                let _ = fs::set_permissions(&ctl, fs::Permissions::from_mode(0o600));
                (ControlListener::Tcp { listener: tl, token }, Some(ctl))
            }
            Err(e) => return Err(io_errno(&e)),
        };

        let mut pipe_fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            let err = io_errno(&std::io::Error::last_os_error());
            drop(listener);
            cleanup_control_files(&sock_path, ctl_path.as_deref());
            return Err(err);
        }
        for &fd in &pipe_fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
        }
        let (wake_read_fd, wake_write_fd) = (pipe_fds[0], pipe_fds[1]);
        let shutdown = Arc::new(AtomicBool::new(false));
        let in_flight = Arc::new((Mutex::new(0usize), Condvar::new()));
        let (t_shutdown, t_in_flight) = (shutdown.clone(), in_flight.clone());

        let handle = thread::Builder::new()
            .name("layrfs2-control".into())
            .spawn(move || {
                accept_loop(listener, wake_read_fd, state, t_shutdown, t_in_flight);
                unsafe { libc::close(wake_read_fd); }
            })
            .map_err(|e| {
                unsafe {
                    libc::close(wake_read_fd);
                    libc::close(wake_write_fd);
                }
                cleanup_control_files(&sock_path, ctl_path.as_deref());
                io_errno(&e)
            })?;

        Ok(Self {
            sock_path,
            ctl_path,
            shutdown,
            wake_write_fd,
            in_flight,
            thread: Some(handle),
        })
    }

    pub(crate) fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if self.wake_write_fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                let _ = libc::write(
                    self.wake_write_fd,
                    &byte as *const u8 as *const libc::c_void,
                    1,
                );
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
        // Wait briefly for any active connection handler threads to finish.
        let (lock, cvar) = &*self.in_flight;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |cnt| *cnt > 0);
        }
        cleanup_control_files(&self.sock_path, self.ctl_path.as_deref());
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct InFlightGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut g) = lock.lock() {
            *g = g.saturating_sub(1);
            if *g == 0 {
                cvar.notify_all();
            }
        }
    }
}

fn accept_loop(
    listener: ControlListener,
    wake_read_fd: RawFd,
    state: Arc<ProjectState>,
    shutdown: Arc<AtomicBool>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
) {
    let listener_fd = listener.raw_fd();
    while !shutdown.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: listener_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shutdown.load(Ordering::Acquire) || (fds[1].revents & libc::POLLIN) != 0 {
            break;
        }
        if (fds[0].revents & libc::POLLIN) == 0 {
            continue;
        }

        loop {
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            let res = match &listener {
                ControlListener::Unix(ul) => ul.accept().map(|(s, _)| {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
                    spawn_conn(s, None, &state, &in_flight);
                }),
                ControlListener::Tcp { listener: tl, token } => tl.accept().map(|(s, _)| {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(IO_TIMEOUT));
                    let _ = s.set_write_timeout(Some(IO_TIMEOUT));
                    spawn_conn(s, Some(token.clone()), &state, &in_flight);
                }),
            };
            match res {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn spawn_conn<S: Read + Write + Send + 'static>(
    mut stream: S,
    required_token: Option<String>,
    state: &Arc<ProjectState>,
    in_flight: &Arc<(Mutex<usize>, Condvar)>,
) {
    let can_spawn = {
        let (lock, _) = &**in_flight;
        if let Ok(mut g) = lock.lock() {
            if *g < MAX_CONCURRENT_CONNS {
                *g += 1;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if can_spawn {
        let st = state.clone();
        let guard = InFlightGuard(in_flight.clone());
        let _ = thread::Builder::new()
            .name("layrfs2-ctrl-req".into())
            .spawn(move || {
                let _guard = guard;
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    handle_connection(stream, required_token.as_deref(), &st);
                }));
            });
    } else {
        let resp = HttpResponse::error(503, "control server busy");
        let _ = write_http_response(&mut stream, &resp);
    }
}

// =============================================================================
// Minimal HTTP/1.1 Parser & Writer (std-only, zero Tokio)
// =============================================================================

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    auth_token: Option<String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json<T: Serialize>(status: u16, val: &T) -> Self {
        let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
        Self { status, body }
    }

    fn error(status: u16, msg: impl ToString) -> Self {
        Self::json(status, &serde_json::json!({ "error": msg.to_string() }))
    }

    fn from_vfs_error(err: VfsError) -> Self {
        let status = match &err {
            VfsError::NotFound => 404,
            VfsError::AlreadyExists | VfsError::Stale => 409,
            VfsError::InvalidInput(_) | VfsError::InvalidCookie => 400,
            VfsError::ReadOnly | VfsError::PermissionDenied => 403,
            _ => 500,
        };
        Self::error(status, err)
    }
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn handle_connection<S: Read + Write>(
    stream: S,
    required_token: Option<&str>,
    state: &ProjectState,
) {
    let mut reader = BufReader::new(stream);
    let resp = match parse_http_request(&mut reader) {
        Ok(Some(req)) => {
            if let Some(expected) = required_token {
                if req.auth_token.as_deref() != Some(expected) {
                    HttpResponse::error(403, "invalid or missing control bearer token")
                } else {
                    dispatch_request(state, &req)
                }
            } else {
                dispatch_request(state, &req)
            }
        }
        Ok(None) => return, // Peer closed before sending a request
        Err(resp) => resp,
    };
    let mut stream = reader.into_inner();
    let _ = write_http_response(&mut stream, &resp);
}

fn read_line_capped<R: BufRead>(
    reader: &mut R,
    max_remaining: &mut usize,
) -> Result<Option<String>, HttpResponse> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| HttpResponse::error(400, format!("read error: {e}")))?;
    if n == 0 {
        return Ok(None);
    }
    if n > *max_remaining {
        return Err(HttpResponse::error(413, "HTTP headers too large"));
    }
    *max_remaining -= n;
    Ok(Some(line))
}

fn parse_http_request<R: BufRead>(reader: &mut R) -> Result<Option<HttpRequest>, HttpResponse> {
    let mut budget = MAX_HEADER_BYTES;
    let Some(req_line) = read_line_capped(reader, &mut budget)? else {
        return Ok(None);
    };
    let req_line = req_line.trim_end_matches(['\r', '\n']);
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpResponse::error(400, "missing HTTP method"))?
        .to_string();
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HttpResponse::error(400, "missing HTTP request target"))?;
    let _version = parts
        .next()
        .filter(|s| s.starts_with("HTTP/"))
        .ok_or_else(|| HttpResponse::error(400, "invalid HTTP version"))?;

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut auth_token: Option<String> = None;

    loop {
        let Some(hdr_line) = read_line_capped(reader, &mut budget)? else {
            return Err(HttpResponse::error(400, "unexpected EOF in HTTP headers"));
        };
        let trimmed = hdr_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let lname = name.trim().to_ascii_lowercase();
            let val = val.trim();
            if lname == "content-length" {
                let len = val
                    .parse::<usize>()
                    .map_err(|_| HttpResponse::error(400, "invalid Content-Length"))?;
                if len > MAX_BODY_BYTES {
                    return Err(HttpResponse::error(413, "request body too large"));
                }
                content_length = Some(len);
            } else if lname == "transfer-encoding"
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if lname == "authorization" {
                if let Some(tok) = val.strip_prefix("Bearer ").or_else(|| val.strip_prefix("bearer ")) {
                    auth_token = Some(tok.trim().to_string());
                }
            } else if lname == "x-layr-token" {
                auth_token = Some(val.to_string());
            }
        }
    }

    let body = if chunked {
        read_chunked_body(reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|e| HttpResponse::error(400, format!("short HTTP body: {e}")))?;
        buf
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        auth_token,
        body,
    }))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpResponse> {
    let mut out = Vec::new();
    let mut size_line = String::new();
    loop {
        size_line.clear();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| HttpResponse::error(400, format!("chunk size read error: {e}")))?;
        if n == 0 {
            return Err(HttpResponse::error(400, "unexpected EOF in chunked body"));
        }
        let hex_part = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HttpResponse::error(400, "invalid chunk size"))?;
        if chunk_len == 0 {
            // Consume optional trailing headers until blank line.
            loop {
                size_line.clear();
                let m = reader.read_line(&mut size_line).unwrap_or(0);
                if m == 0 || size_line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err(HttpResponse::error(413, "chunked body too large"));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|e| HttpResponse::error(400, format!("short chunk body: {e}")))?;
        // Consume trailing CRLF after chunk data.
        size_line.clear();
        let _ = reader.read_line(&mut size_line);
    }
    Ok(out)
}

fn write_http_response<W: Write>(writer: &mut W, resp: &HttpResponse) -> std::io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        status_reason(resp.status),
        resp.body.len()
    )?;
    writer.write_all(&resp.body)?;
    writer.flush()
}

// =============================================================================
// JSON Request / Response Types & Route Handlers
// =============================================================================

#[derive(Deserialize)]
struct MountCommon {
    state_dir: String,
    #[serde(default)]
    layers_json: Option<serde_json::Value>,
    #[serde(default)]
    baseline_mtime: i64,
    #[serde(default)]
    managed_links: BTreeMap<String, String>,
    #[serde(default)]
    write_policy: Option<layr_vfs_core::WritePolicy>,
}

#[derive(Deserialize)]
struct AddLineRequest {
    line_name: String,
    #[serde(flatten)]
    mount: MountCommon,
}

#[derive(Deserialize)]
struct RemoveLineRequest {
    line_name: String,
    expected_token: Option<String>,
}

#[derive(Deserialize)]
struct ForkLineRequest {
    src_line: String,
    dst_line: String,
    dst_state_dir: String,
    #[serde(default, alias = "dst_managed_links")]
    managed_links: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct AddRunRequest {
    #[serde(alias = "run_id")]
    run_name: String,
    #[serde(flatten)]
    mount: MountCommon,
}

#[derive(Deserialize)]
struct RemoveRunRequest {
    #[serde(alias = "run_id")]
    run_name: String,
}

#[derive(Deserialize)]
struct CheckpointRequest {
    line_name: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct RollbackRequest {
    line_name: String,
    #[serde(default)]
    epoch: Option<u64>,
}

#[derive(Deserialize)]
struct SwitchBaseRequest {
    line_name: String,
    #[serde(default)]
    layers_json: Option<serde_json::Value>,
    #[serde(default)]
    baseline_mtime: Option<i64>,
    #[serde(default = "default_true")]
    reset_upper: bool,
    #[serde(default)]
    clear_paths: Vec<String>,
}

fn default_true() -> bool { true }

fn parse_optional_layers(
    val: Option<&serde_json::Value>,
    default_mtime: i64,
) -> Result<Vec<LayerSpec>, HttpResponse> {
    match val {
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        Some(serde_json::Value::String(s)) => parse_layers_json(s, default_mtime)
            .map_err(|_| HttpResponse::error(400, "invalid layers_json string")),
        Some(other) => parse_layers_value(other, default_mtime)
            .map_err(|_| HttpResponse::error(400, "invalid layers_json array")),
    }
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16))
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_add_mount(state: &ProjectState, is_run: bool, name: &str, m: &MountCommon) -> HttpResponse {
    let field = if is_run { "run_name" } else { "line_name" };
    if name.is_empty() || m.state_dir.is_empty() {
        return HttpResponse::error(400, format!("{field} and state_dir are required"));
    }
    let bm = state.effective_baseline(m.baseline_mtime);
    let layers = match parse_optional_layers(m.layers_json.as_ref(), bm) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    let mut cfg = LineConfig::new(name, Path::new(&m.state_dir), state.pool.clone(), state.project.tree_cache(), layers, bm);
    if let Some(wp) = m.write_policy.clone() { cfg = cfg.with_write_policy(wp); }
    let vfs = match LineVfs::open(cfg) {
        Ok(v) => Arc::new(v),
        Err(e) => return HttpResponse::from_vfs_error(e),
    };
    for (rel, target) in &m.managed_links {
        if let Err(e) = vfs.set_managed_link(rel, target) {
            return HttpResponse::from_vfs_error(e);
        }
    }
    let res = if is_run { state.project.add_run(name, vfs) } else { state.project.add_line(name, vfs) };
    match res {
        Ok(root_ino) => HttpResponse::json(200, &serde_json::json!({ "ok": true, field: name, "root_ino": root_ino })),
        Err(e) => HttpResponse::from_vfs_error(e),
    }
}

fn dispatch_request(state: &ProjectState, req: &HttpRequest) -> HttpResponse {
    macro_rules! body_json {
        ($ty:ty) => {
            match serde_json::from_slice::<$ty>(&req.body) {
                Ok(v) => v,
                Err(e) => return HttpResponse::error(400, e),
            }
        };
    }
    macro_rules! mounted_line {
        ($name:expr) => {
            match state.project.line($name) {
                Some(v) => v,
                None => return HttpResponse::error(404, format!("line '{}' not mounted", $name)),
            }
        };
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/_host/health") => HttpResponse::json(
            200,
            &serde_json::json!({
                "pid": std::process::id(),
                "vfs_backend": "macos-fskit",
                "mounted_lines": state.project.list_lines(),
                "mounted_runs": state.project.list_runs(),
                "partial_switch_base": true,
                "persistent_line_policy": true,
            }),
        ),
        ("POST", "/_host/add-line") => {
            let r = body_json!(AddLineRequest);
            handle_add_mount(state, false, &r.line_name, &r.mount)
        }
        ("POST", "/_host/remove-line") => {
            let r = body_json!(RemoveLineRequest);
            match state.project.remove_line_if_unchanged(&r.line_name, r.expected_token.as_deref()) {
                Ok(Some(_)) => {
                    state.clear_eof_tails();
                    HttpResponse::json(200, &serde_json::json!({ "ok": true, "token_checked": r.expected_token.is_some() }))
                }
                Ok(None) => HttpResponse::error(404, format!("line '{}' not mounted", r.line_name)),
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("POST", "/_host/fork-line") => {
            let r = body_json!(ForkLineRequest);
            if r.src_line.is_empty() || r.dst_line.is_empty() || r.dst_state_dir.is_empty() {
                return HttpResponse::error(400, "src_line, dst_line, and dst_state_dir are required");
            }
            match state.project.fork_line(&r.src_line, &r.dst_line, Path::new(&r.dst_state_dir)) {
                Ok(forked) => {
                    for (rel, target) in &r.managed_links {
                        if let Err(e) = forked.set_managed_link(rel, target) {
                            let _ = state.project.remove_line(&r.dst_line);
                            return HttpResponse::from_vfs_error(e);
                        }
                    }
                    HttpResponse::json(200, &serde_json::json!({
                        "ok": true, "write_policy": forked.write_policy(), "baseline_mtime": forked.baseline_mtime()
                    }))
                }
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("POST", "/_host/add-run") => {
            let r = body_json!(AddRunRequest);
            handle_add_mount(state, true, &r.run_name, &r.mount)
        }
        ("POST", "/_host/remove-run") => {
            let r = body_json!(RemoveRunRequest);
            match state.project.remove_run(&r.run_name) {
                Ok(Some(_)) => { state.clear_eof_tails(); HttpResponse::json(200, &serde_json::json!({ "ok": true })) }
                Ok(None) => HttpResponse::error(404, format!("run '{}' not mounted", r.run_name)),
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("POST", "/_host/checkpoint") => {
            let r = body_json!(CheckpointRequest);
            match mounted_line!(&r.line_name).checkpoint(&r.label) {
                Ok(epoch) => HttpResponse::json(200, &serde_json::json!({ "epoch": epoch })),
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("POST", "/_host/rollback") => {
            let r = body_json!(RollbackRequest);
            let vfs = mounted_line!(&r.line_name);
            let Some(target) = r.epoch.or_else(|| vfs.epochs().iter().rev().find(|e| e.frozen).map(|e| e.epoch_id)) else {
                return HttpResponse::error(400, "no checkpoints saved on live mount");
            };
            match vfs.rollback(target) {
                Ok(()) => { state.clear_eof_tails(); HttpResponse::json(200, &serde_json::json!({ "epoch": target })) }
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("POST", "/_host/switch-base") => {
            let r = body_json!(SwitchBaseRequest);
            let vfs = mounted_line!(&r.line_name);
            let bm = r.baseline_mtime.map(|m| state.effective_baseline(m)).unwrap_or(state.default_baseline_mtime);
            let layers = match parse_optional_layers(r.layers_json.as_ref(), bm) {
                Ok(l) => l,
                Err(resp) => return resp,
            };
            match vfs.switch_base_clearing_paths(layers, r.baseline_mtime, r.reset_upper, &r.clear_paths) {
                Ok(_) => { state.clear_eof_tails(); HttpResponse::json(200, &serde_json::json!({ "ok": true })) }
                Err(e) => HttpResponse::from_vfs_error(e),
            }
        }
        ("GET", "/_host/overlaps") => {
            let Some(line) = parse_query(&req.query).remove("line").filter(|s| !s.is_empty()) else {
                return HttpResponse::error(400, "missing 'line' query param");
            };
            let mut overlaps: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
            if let Some(dirty) = state.project.line(&line).and_then(|cur| cur.open_dirty_paths()) {
                let mut siblings: Vec<_> = state.project.list_lines().into_iter()
                    .filter(|l| l != &line)
                    .filter_map(|l| state.project.line(&l).map(|v| (l, v)))
                    .collect();
                siblings.sort_by(|a, b| a.0.cmp(&b.0));
                for p in dirty {
                    let sibs: Vec<String> = siblings.iter()
                        .filter_map(|(name, v)| v.who_else_snapshot(&p).is_some_and(|(_, d)| d).then(|| name.clone()))
                        .collect();
                    if !sibs.is_empty() { overlaps.insert(p, sibs); }
                }
            }
            HttpResponse::json(200, &serde_json::json!({ "overlaps": overlaps }))
        }
        ("GET", "/_host/who-else") => {
            let rel_path = parse_query(&req.query).remove("path").unwrap_or_default();
            let mut covered_lines = Vec::new();
            let mut dirty_lines = Vec::new();
            let mut lower_by_line = std::collections::BTreeMap::new();
            for l in state.project.list_lines() {
                if let Some(v) = state.project.line(&l) && let Some((lower, is_dirty)) = v.who_else_snapshot(&rel_path) {
                    covered_lines.push(l.clone());
                    if is_dirty { dirty_lines.push(l.clone()); }
                    lower_by_line.insert(l, lower);
                }
            }
            HttpResponse::json(200, &serde_json::json!({
                "covered_lines": covered_lines, "dirty_lines": dirty_lines, "lower_by_line": lower_by_line,
            }))
        }
        ("GET", "/_host/fsmonitor") => {
            let params = parse_query(&req.query);
            let line = params.get("line").cloned().unwrap_or_default();
            if line.is_empty() {
                return HttpResponse::error(400, "missing 'line' query parameter");
            }
            let token = params.get("token").map(String::as_str).unwrap_or("0");
            let vfs = mounted_line!(&line);
            let (new_tok, paths) = vfs.fsmonitor_query_v2(token);
            let (lower, dirty_paths) = vfs.dirty_against_lower();
            HttpResponse::json(200, &serde_json::json!({ "token": new_tok, "paths": paths, "dirty_paths": dirty_paths, "lower": lower }))
        }
        _ => HttpResponse::error(404, format!("unknown control route {} {}", req.method, req.path)),
    }
}
