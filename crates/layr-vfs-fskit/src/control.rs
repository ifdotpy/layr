//! Zero-Tokio local Unix-socket HTTP/1.1 control server for `layr-vfs-fskit`.
//!
//! Binds `<project_dir>/layrfs2.sock` (mode `0600`) on a lightweight background
//! thread using `std::os::unix::net::UnixListener` + `libc::poll` + a self-pipe
//! wakeup fd so `stop()` / `layr_vfs_project_close()` shuts down instantly with
//! zero polling and removes the socket file cleanly.

use crate::{Errno, ProjectState, parse_layers_json, parse_layers_value};
use Ordering::*;
use VfsError::*;
use layr_objects::fsutil::parse_query_form;
use layr_vfs_core::{
    LayerSpec, LineVfs, VfsError, VfsResult, WritePolicy,
    overlap::{collect_line_overlaps, collect_line_who_else},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, Permissions, remove_file, set_permissions, symlink_metadata},
    io::{self, BufRead, BufReader, PipeReader, PipeWriter, Read, Write},
    net::TcpListener,
    os::fd::{AsRawFd, RawFd},
    os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
    os::unix::net::UnixListener,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_CONNS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Number of requests being served, and the signal that it reached zero.
type InFlight = Arc<(Mutex<usize>, Condvar)>;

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

fn generate_hex_token() -> Result<String, Errno> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn cleanup_control_files(sock_path: &Path, ctl_path: Option<&Path>) {
    if symlink_metadata(sock_path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = remove_file(sock_path);
    }
    if let Some(ctl) = ctl_path {
        let _ = remove_file(ctl);
    }
}

pub(crate) struct ControlServer {
    sock_path: PathBuf,
    ctl_path: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    /// Holding the read end too keeps the wakeup write from raising `SIGPIPE` in the host process.
    wake: (Arc<PipeReader>, PipeWriter),
    in_flight: InFlight,
    thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    pub(crate) fn start(state: Arc<ProjectState>, sock_path: PathBuf) -> Result<Self, Errno> {
        // Remove stale socket file if present, refusing to clobber non-socket files.
        match symlink_metadata(&sock_path) {
            Ok(meta) if meta.file_type().is_socket() => remove_file(&sock_path)?,
            Ok(_) => return Err(Errno(libc::EEXIST)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let (listener, ctl_path) = match UnixListener::bind(&sock_path) {
            Ok(ul) => {
                let _ = set_permissions(&sock_path, Permissions::from_mode(0o600));
                if let Err(e) = ul.set_nonblocking(true) {
                    let _ = remove_file(&sock_path);
                    return Err(e.into());
                }
                (ControlListener::Unix(ul), None)
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidInput) => {
                // Inside macOS App Sandbox (FSKit .appex), binding AF_UNIX outside the sandbox
                // container returns EPERM; fall back to loopback TCP with a 0600 bearer-token
                // descriptor file (`<project>/layrfs2.ctl`).
                let tl = TcpListener::bind("127.0.0.1:0")?;
                let addr = tl.local_addr()?.to_string();
                tl.set_nonblocking(true)?;
                let token = generate_hex_token()?;
                let ctl = sock_path.with_extension("ctl");
                let _ = remove_file(&ctl);
                let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&ctl)?;
                f.write_all(json!({ "addr": addr, "token": token }).to_string().as_bytes())?;
                f.set_permissions(Permissions::from_mode(0o600))?;
                (ControlListener::Tcp { listener: tl, token }, Some(ctl))
            }
            Err(e) => return Err(e.into()),
        };

        let shutdown = Arc::new(AtomicBool::new(false));
        let in_flight = InFlight::default();
        let (t_shutdown, t_in_flight) = (shutdown.clone(), in_flight.clone());
        let started = io::pipe().and_then(|(wake_rx, wake_tx)| {
            let wake_rx = Arc::new(wake_rx);
            let t_wake_rx = wake_rx.clone();
            let thread = thread::Builder::new()
                .name("layrfs2-control".into())
                .spawn(move || accept_loop(listener, &t_wake_rx, state, t_shutdown, t_in_flight))?;
            Ok(((wake_rx, wake_tx), thread))
        });
        match started {
            Ok((wake, thread)) => Ok(Self { sock_path, ctl_path, shutdown, wake, in_flight, thread: Some(thread) }),
            Err(e) => {
                cleanup_control_files(&sock_path, ctl_path.as_deref());
                Err(e.into())
            }
        }
    }
}

impl Drop for ControlServer {
    /// Stop accepting, wait for the requests in flight, and remove the socket files.
    fn drop(&mut self) {
        self.shutdown.store(true, SeqCst);
        // The only write to this pipe, so it always has room and cannot block.
        let _ = self.wake.1.write_all(&[1]);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let (lock, cvar) = &*self.in_flight;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |cnt| *cnt > 0);
        }
        cleanup_control_files(&self.sock_path, self.ctl_path.as_deref());
    }
}

fn unix_peer_uid_matches(fd: RawFd) -> bool {
    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    {
        let (mut euid, mut egid): (libc::uid_t, libc::gid_t) = (0, 0);
        unsafe { libc::getpeereid(fd, &mut euid, &mut egid) == 0 && euid == libc::geteuid() }
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred { pid: 0, uid: libc::uid_t::MAX, gid: libc::gid_t::MAX };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        unsafe {
            libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut cred as *mut libc::ucred).cast(), &mut len) == 0
                && cred.uid == libc::geteuid()
        }
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "linux"
    )))]
    {
        let _ = fd;
        true
    }
}

fn accept_loop(
    listener: ControlListener,
    wake_rx: &PipeReader,
    state: Arc<ProjectState>,
    shutdown: Arc<AtomicBool>,
    in_flight: InFlight,
) {
    let listener_fd = listener.raw_fd();
    while !shutdown.load(Acquire) {
        let mut fds = [
            libc::pollfd { fd: listener_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake_rx.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if shutdown.load(Acquire) || (fds[1].revents & libc::POLLIN) != 0 {
            break;
        }
        if (fds[0].revents & libc::POLLIN) == 0 {
            continue;
        }
        loop {
            if shutdown.load(Acquire) {
                return;
            }
            let res = match &listener {
                ControlListener::Unix(ul) => ul.accept().map(|(s, _)| {
                    if !unix_peer_uid_matches(s.as_raw_fd()) {
                        return;
                    }
                    let _ =
                        (s.set_nonblocking(false), s.set_read_timeout(Some(IO_TIMEOUT)), s.set_write_timeout(Some(IO_TIMEOUT)));
                    spawn_conn(s, None, &state, &in_flight);
                }),
                ControlListener::Tcp { listener: tl, token } => tl.accept().map(|(s, _)| {
                    let _ = (
                        s.set_nodelay(true),
                        s.set_nonblocking(false),
                        s.set_read_timeout(Some(IO_TIMEOUT)),
                        s.set_write_timeout(Some(IO_TIMEOUT)),
                    );
                    spawn_conn(s, Some(token.clone()), &state, &in_flight);
                }),
            };
            match res {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
}

fn spawn_conn<S: Read + Write + Send + 'static>(
    mut stream: S,
    required_token: Option<String>,
    state: &Arc<ProjectState>,
    in_flight: &InFlight,
) {
    let can_spawn = in_flight.0.lock().is_ok_and(|mut g| (*g < MAX_CONCURRENT_CONNS).then(|| *g += 1).is_some());
    if can_spawn {
        let st = state.clone();
        let guard = std::mem::DropGuard::new(in_flight.clone(), |inf| {
            if let Ok(mut g) = inf.0.lock() {
                *g = g.saturating_sub(1);
                if *g == 0 {
                    inf.1.notify_all();
                }
            }
        });
        let _ = thread::Builder::new().name("layrfs2-ctrl-req".into()).spawn(move || {
            let _guard = guard;
            let _ = catch_unwind(AssertUnwindSafe(|| handle_connection(stream, required_token.as_deref(), &st)));
        });
    } else {
        let _ = write_http_response(&mut stream, &http_err(503, "control server busy"));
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
    fn json(status: u16, val: &Value) -> Self {
        Self { status, body: val.to_string().into_bytes() }
    }

    fn error(status: u16, msg: impl ToString) -> Self {
        Self::json(status, &json!({ "error": msg.to_string() }))
    }
}

impl From<VfsError> for HttpResponse {
    fn from(err: VfsError) -> Self {
        let status = match &err {
            NotFound => 404,
            AlreadyExists | Stale => 409,
            InvalidInput(_) | InvalidCookie => 400,
            ReadOnly | PermissionDenied => 403,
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

fn handle_connection<S: Read + Write>(stream: S, required_token: Option<&str>, state: &ProjectState) {
    let mut reader = BufReader::new(stream);
    let resp = match parse_http_request(&mut reader) {
        Ok(Some(req)) if required_token.is_some_and(|token| req.auth_token.as_deref() != Some(token)) => {
            http_err(403, "invalid or missing control bearer token")
        }
        Ok(Some(req)) => dispatch_request(state, &req).unwrap_or_else(|error| error),
        Ok(None) => return, // Peer closed before sending a request
        Err(resp) => resp,
    };
    let mut stream = reader.into_inner();
    let _ = write_http_response(&mut stream, &resp);
}

fn read_line_capped<R: BufRead>(reader: &mut R, max_remaining: &mut usize) -> Result<Option<String>, HttpResponse> {
    let mut line = String::new();
    let cap = (*max_remaining).saturating_add(1) as u64;
    let n = reader.by_ref().take(cap).read_line(&mut line).map_err(|e| http_err(400, format!("read error: {e}")))?;
    if n == 0 {
        return Ok(None);
    }
    if n > *max_remaining {
        return Err(http_err(413, "HTTP headers too large"));
    }
    *max_remaining -= n;
    Ok(Some(line))
}

fn parse_http_request<R: BufRead>(reader: &mut R) -> Result<Option<HttpRequest>, HttpResponse> {
    let mut budget = MAX_HEADER_BYTES;
    let Some(req_line) = read_line_capped(reader, &mut budget)? else {
        return Ok(None);
    };
    let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let method = parts.next().ok_or_else(|| http_err(400, "missing HTTP method"))?.to_string();
    let target = parts.next().ok_or_else(|| http_err(400, "missing HTTP request target"))?;
    parts.next().filter(|s| s.starts_with("HTTP/")).ok_or_else(|| http_err(400, "invalid HTTP version"))?;
    let (path, query) =
        target.split_once('?').map_or((target.to_string(), String::new()), |(p, q)| (p.to_string(), q.to_string()));
    let (mut content_length, mut chunked, mut auth_token) = (None, false, None);
    loop {
        let Some(hdr_line) = read_line_capped(reader, &mut budget)? else {
            return Err(http_err(400, "unexpected EOF in HTTP headers"));
        };
        let trimmed = hdr_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            let (lname, val) = (name.trim().to_ascii_lowercase(), val.trim());
            match lname.as_str() {
                "content-length" => {
                    let len = val.parse::<usize>().map_err(|_| http_err(400, "invalid Content-Length"))?;
                    if len > MAX_BODY_BYTES {
                        return Err(http_err(413, "request body too large"));
                    }
                    content_length = Some(len);
                }
                "transfer-encoding" if val.to_ascii_lowercase().contains("chunked") => chunked = true,
                "authorization" => {
                    if let Some(tok) = val.strip_prefix("Bearer ").or_else(|| val.strip_prefix("bearer ")) {
                        auth_token = Some(tok.trim().to_string());
                    }
                }
                "x-layr-token" => auth_token = Some(val.to_string()),
                _ => {}
            }
        }
    }
    let body = if chunked {
        read_chunked_body(reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).map_err(|e| http_err(400, format!("short HTTP body: {e}")))?;
        buf
    } else {
        vec![]
    };
    Ok(Some(HttpRequest { method, path, query, auth_token, body }))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpResponse> {
    let mut out = vec![];
    loop {
        let mut line_cap = 1024usize;
        let Some(size_line) = read_line_capped(reader, &mut line_cap)? else {
            return Err(http_err(400, "unexpected EOF in chunked body"));
        };
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| http_err(400, "invalid chunk size"))?;
        if chunk_len == 0 {
            let mut trailer_budget = MAX_HEADER_BYTES;
            while let Some(tl) = read_line_capped(reader, &mut trailer_budget)? {
                if tl.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err(http_err(413, "chunked body too large"));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..]).map_err(|e| http_err(400, format!("short chunk body: {e}")))?;
        let mut crlf_cap = 16usize;
        let _ = read_line_capped(reader, &mut crlf_cap)?;
    }
    Ok(out)
}

fn write_http_response<W: Write>(writer: &mut W, resp: &HttpResponse) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        status_reason(resp.status),
        resp.body.len()
    );
    let mut out = Vec::with_capacity(head.len() + resp.body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(&resp.body);
    writer.write_all(&out)?;
    writer.flush()
}

// =============================================================================
// JSON Request / Response Types & Route Handlers
// =============================================================================

#[derive(Deserialize)]
struct MountCommon {
    state_dir: String,
    layers_json: Option<Value>,
    #[serde(default)]
    baseline_mtime: i64,
    #[serde(default)]
    managed_links: BTreeMap<String, String>,
    write_policy: Option<WritePolicy>,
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
    epoch: Option<u64>,
}

#[derive(Deserialize)]
struct SwitchBaseRequest {
    line_name: String,
    layers_json: Option<Value>,
    baseline_mtime: Option<i64>,
    #[serde(default = "default_true")]
    reset_upper: bool,
    #[serde(default)]
    clear_paths: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn parse_optional_layers(val: Option<&Value>, default_mtime: i64) -> Result<Vec<LayerSpec>, HttpResponse> {
    match val {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => parse_layers_json(s, default_mtime).map_err(|_| http_err(400, "invalid layers_json string")),
        Some(other) => parse_layers_value(other, default_mtime).map_err(|_| http_err(400, "invalid layers_json array")),
    }
}

fn set_managed_links(vfs: &LineVfs, links: &BTreeMap<String, String>) -> VfsResult<()> {
    for (rel, target) in links {
        vfs.set_managed_link(rel, target)?;
    }
    Ok(())
}

fn http_err(status: u16, msg: impl std::fmt::Display) -> HttpResponse {
    HttpResponse::error(status, msg)
}

fn not_mounted(kind: &str, name: &str) -> HttpResponse {
    http_err(404, format!("{kind} '{name}' not mounted"))
}

fn mounted_line(state: &ProjectState, name: &str) -> Result<Arc<LineVfs>, HttpResponse> {
    state.project.line(name).ok_or_else(|| not_mounted("line", name))
}

fn mounted_lines(state: &ProjectState) -> impl Iterator<Item = (String, Arc<LineVfs>)> {
    state.project.list_lines().into_iter().filter_map(|name| state.project.line(&name).map(|vfs| (name, vfs)))
}

fn parse_body<T: DeserializeOwned>(req: &HttpRequest) -> Result<T, HttpResponse> {
    serde_json::from_slice(&req.body).map_err(|e| http_err(400, e))
}

fn add_mount(state: &ProjectState, is_run: bool, name: &str, m: MountCommon) -> Result<Value, HttpResponse> {
    let field = if is_run { "run_name" } else { "line_name" };
    if name.is_empty() || m.state_dir.is_empty() {
        return Err(http_err(400, format!("{field} and state_dir are required")));
    }
    let bm = state.effective_baseline(m.baseline_mtime);
    let layers = parse_optional_layers(m.layers_json.as_ref(), bm)?;
    let vfs = state.open_vfs(name, &m.state_dir, layers, bm, m.write_policy.unwrap_or_default())?;
    set_managed_links(&vfs, &m.managed_links)?;
    let root_ino = if is_run { state.project.add_run(name, vfs)? } else { state.project.add_line(name, vfs)? };
    Ok(json!({ "ok": true, field: name, "root_ino": root_ino }))
}

/// Answer one control request. Both variants are complete responses, so that `?` can end a route early.
fn dispatch_request(state: &ProjectState, req: &HttpRequest) -> Result<HttpResponse, HttpResponse> {
    let reply = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/_host/health") => json!({
            "pid": std::process::id(),
            "vfs_backend": "macos-fskit",
            "mounted_lines": state.project.list_lines(),
            "mounted_runs": state.project.list_runs(),
            "partial_switch_base": true,
            "keep_baseline": true,
            "persistent_line_policy": true,
            "tracks_writable_opens": false,
            "write_dirty_tracking": true,
        }),
        ("POST", "/_host/add-line") => {
            let r: AddLineRequest = parse_body(req)?;
            add_mount(state, false, &r.line_name, r.mount)?
        }
        ("POST", "/_host/remove-line") => {
            let r: RemoveLineRequest = parse_body(req)?;
            state
                .project
                .remove_line_if_unchanged(&r.line_name, r.expected_token.as_deref())?
                .ok_or_else(|| not_mounted("line", &r.line_name))?;
            json!({ "ok": true, "token_checked": r.expected_token.is_some() })
        }
        ("POST", "/_host/fork-line") => {
            let r: ForkLineRequest = parse_body(req)?;
            if r.src_line.is_empty() || r.dst_line.is_empty() || r.dst_state_dir.is_empty() {
                return Err(http_err(400, "src_line, dst_line, and dst_state_dir are required"));
            }
            let forked = state.project.fork_line(&r.src_line, &r.dst_line, Path::new(&r.dst_state_dir))?;
            if let Err(e) = set_managed_links(&forked, &r.managed_links) {
                let _ = state.project.remove_line(&r.dst_line);
                return Err(e.into());
            }
            json!({ "ok": true, "write_policy": forked.write_policy(), "baseline_mtime": forked.baseline_mtime() })
        }
        ("POST", "/_host/add-run") => {
            let r: AddRunRequest = parse_body(req)?;
            add_mount(state, true, &r.run_name, r.mount)?
        }
        ("POST", "/_host/remove-run") => {
            let r: RemoveRunRequest = parse_body(req)?;
            state.project.remove_run(&r.run_name)?.ok_or_else(|| not_mounted("run", &r.run_name))?;
            json!({ "ok": true })
        }
        ("POST", "/_host/checkpoint") => {
            let r: CheckpointRequest = parse_body(req)?;
            json!({ "epoch": mounted_line(state, &r.line_name)?.checkpoint(&r.label)? })
        }
        ("POST", "/_host/rollback") => {
            let r: RollbackRequest = parse_body(req)?;
            let vfs = mounted_line(state, &r.line_name)?;
            let target = r
                .epoch
                .or_else(|| vfs.epochs().iter().rev().find(|e| e.frozen).map(|e| e.epoch_id))
                .ok_or_else(|| http_err(400, "no checkpoints saved on live mount"))?;
            vfs.rollback(target)?;
            json!({ "epoch": target })
        }
        ("POST", "/_host/switch-base") => {
            let r: SwitchBaseRequest = parse_body(req)?;
            let vfs = mounted_line(state, &r.line_name)?;
            let bm = state.effective_baseline(r.baseline_mtime.unwrap_or(0));
            let layers = parse_optional_layers(r.layers_json.as_ref(), bm)?;
            vfs.switch_base_clearing_paths(layers, r.baseline_mtime, r.reset_upper, &r.clear_paths)?;
            json!({ "ok": true, "baseline_mtime": vfs.baseline_mtime() })
        }
        ("GET", "/_host/overlaps") => {
            let line = parse_query_form(&req.query)
                .remove("line")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| http_err(400, "missing 'line' query param"))?;
            let siblings = mounted_lines(state).filter(|(name, _)| *name != line).collect();
            json!({ "overlaps": collect_line_overlaps(state.project.line(&line).as_deref(), siblings) })
        }
        ("GET", "/_host/who-else") => {
            let rel_path = parse_query_form(&req.query).remove("path").unwrap_or_default();
            let (covered_lines, dirty_lines, lower_by_line) = collect_line_who_else(mounted_lines(state), &rel_path);
            json!({
                "tracks_writable_opens": false,
                "write_dirty_tracking": true,
                "covered_lines": covered_lines, "dirty_lines": dirty_lines, "lower_by_line": lower_by_line,
            })
        }
        ("GET", "/_host/live-dirty") => {
            // Every mounted line's lower trees and dirty paths in one reply: the overlap radar of
            // a project with many live lines costs one request, not one per line.
            let lines: serde_json::Map<String, Value> = mounted_lines(state)
                .map(|(name, vfs)| {
                    let (lower, dirty_paths) = vfs.dirty_against_lower();
                    (name, json!({ "lower": lower, "dirty_paths": dirty_paths }))
                })
                .collect();
            json!({ "lines": lines, "tracks_writable_opens": false, "write_dirty_tracking": true })
        }
        ("GET", "/_host/fsmonitor") => {
            let mut params = parse_query_form(&req.query);
            let line =
                params.remove("line").filter(|s| !s.is_empty()).ok_or_else(|| http_err(400, "missing 'line' query parameter"))?;
            let vfs = mounted_line(state, &line)?;
            let (token, paths) = vfs.fsmonitor_query_v2(params.get("token").map_or("0", String::as_str));
            let (lower, dirty_paths) = vfs.dirty_against_lower();
            json!({
                "token": token, "paths": paths, "dirty_paths": dirty_paths, "lower": lower,
                "tracks_writable_opens": false, "write_dirty_tracking": true,
            })
        }
        _ => return Err(http_err(404, format!("unknown control route {} {}", req.method, req.path))),
    };
    Ok(HttpResponse::json(200, &reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_token_and_bounded_line_reader() {
        let tok = generate_hex_token().ok().expect("generate_hex_token");
        assert_eq!(tok.len(), 64);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(tok, "0".repeat(64));

        // Oversized line without newline must be rejected cleanly without unbounded buffering.
        let big = vec![b'A'; 2048];
        let mut rdr = BufReader::new(big.as_slice());
        let mut rem = 128usize;
        assert!(read_line_capped(&mut rdr, &mut rem).is_err());

        // Short line within cap succeeds.
        let ok = b"GET /_host/health HTTP/1.1\r\n";
        let mut rdr2 = BufReader::new(ok.as_slice());
        let mut rem2 = 128usize;
        let line = read_line_capped(&mut rdr2, &mut rem2).ok().flatten();
        assert_eq!(line.as_deref(), Some("GET /_host/health HTTP/1.1\r\n"));

        // Same-UID Unix socket pair must satisfy peer credential verification.
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(unix_peer_uid_matches(a.as_raw_fd()));
    }
}
