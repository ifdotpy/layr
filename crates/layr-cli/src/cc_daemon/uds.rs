//! Unix domain socket transport for `layr-cc`.

use super::{
    CLIENT_IO_TIMEOUT, CcDaemonState, DEFAULT_MAX_PENDING, IDLE_READ_TIMEOUT, run_accept, run_cc_client, serve_cc_io, skip_daemon,
};
use anyhow::{Context, Result};
use layr_objects::fsutil::{short_uds_path, unix_peer_uid_matches};
use libc::*;
use std::ffi::CString;
use std::fs;
use std::io::{BufReader, Error, ErrorKind, Result as IoResult};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader as TokioBufReader;
use tokio::net::UnixListener;
use tokio::sync::oneshot;

/// Select the release-versioned IPC path (shortening Unix socket paths for macOS's 104-byte limit).
pub(super) fn cc_socket_path(home: &Path) -> PathBuf {
    short_uds_path(home, concat!("cc-", env!("CARGO_PKG_VERSION"), ".sock"), "layr-cc")
}

pub fn spawn_cc_uds_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
    spawn_cc_uds_server_with(home, DEFAULT_MAX_PENDING, IDLE_READ_TIMEOUT)
}

/// Bind a `0600` owner-only Unix domain listener atomically (removing any stale socket first).
pub(crate) fn bind_uds_0600(sock: &Path, label: &str, backlog: u32) -> Result<UnixListener> {
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p)?;
    }
    let _ = fs::remove_file(sock);
    let bind_err = || format!("bind {label} {}", sock.display());
    #[cfg(target_os = "linux")]
    let listener = {
        #[expect(clippy::disallowed_methods)]
        let s = tokio::net::UnixSocket::new_stream().with_context(|| format!("create {label}"))?;
        s.set_permissions(tokio::net::unix::Permissions::from_mode(0o600)).with_context(|| format!("chmod 0600 {label}"))?;
        s.bind(sock).with_context(bind_err)?;
        s.listen(backlog).with_context(|| format!("listen {label} {}", sock.display()))?
    };
    #[cfg(not(target_os = "linux"))]
    let listener = {
        let _ = backlog;
        UnixListener::bind(sock).with_context(bind_err)?
    };
    let _ = fs::set_permissions(sock, fs::Permissions::from_mode(0o600));
    Ok(listener)
}

pub(super) fn spawn_cc_uds_server_with(
    home: PathBuf,
    max_pending: usize,
    idle_timeout: Duration,
) -> Result<(PathBuf, oneshot::Sender<()>)> {
    let sock = cc_socket_path(&home);
    let listener = bind_uds_0600(&sock, "layr-cc UDS", u32::MAX)?;
    let uid = unsafe { geteuid() };
    let (st, (tx, rx)) = (Arc::new(CcDaemonState::with_pending_cap(home, max_pending)), oneshot::channel());
    let ret = sock.clone();
    tokio::spawn(async move {
        run_accept(
            rx,
            || async {
                let (s, _) = listener.accept().await?;
                if !unix_peer_uid_matches(s.as_raw_fd(), uid) {
                    return Err(Error::new(ErrorKind::PermissionDenied, "peer UID mismatch"));
                }
                Ok(s)
            },
            move |s| {
                let st = st.clone();
                async move {
                    let (r, w) = s.into_split();
                    serve_cc_io(TokioBufReader::new(r), w, st, idle_timeout).await;
                }
            },
        )
        .await;
        let _ = fs::remove_file(&sock);
    });
    Ok((ret, tx))
}

/// Connect to a local Unix stream socket with a bounded connect deadline, optionally verifying
/// both socket inode UID and kernel peer credentials (`SO_PEERCRED`/`getpeereid`).
pub(crate) fn connect_uds_checked(sock: &Path, check_uid: bool, timeout: Duration) -> IoResult<UnixStream> {
    let uid = unsafe { geteuid() };
    if check_uid && fs::symlink_metadata(sock)?.uid() != uid {
        return Err(Error::new(ErrorKind::PermissionDenied, "socket owned by another UID"));
    }
    let cpath =
        CString::new(sock.as_os_str().as_bytes()).map_err(|_| Error::new(ErrorKind::InvalidInput, "NUL in socket path"))?;
    let mut addr: sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = AF_UNIX as sa_family_t;
    let bytes = cpath.as_bytes_with_nul();
    if bytes.len() > addr.sun_path.len() {
        return Err(Error::new(ErrorKind::InvalidInput, "Unix socket path exceeds sun_path"));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr.sun_path.as_mut_ptr().cast::<u8>(), bytes.len());
    }
    #[expect(clippy::disallowed_methods)]
    let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    let s = unsafe { UnixStream::from_raw_fd(fd) };
    let _ = unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) };
    s.set_nonblocking(true)?;
    #[expect(clippy::disallowed_methods)]
    let rc = unsafe { connect(fd, (&addr as *const sockaddr_un).cast(), size_of::<sockaddr_un>() as socklen_t) };
    if rc < 0 {
        let err = Error::last_os_error();
        if err.kind() != ErrorKind::WouldBlock && err.raw_os_error() != Some(EINPROGRESS) {
            return Err(err);
        }
        let ms = timeout.as_millis().min(i32::MAX as u128) as c_int;
        let mut pfd = pollfd { fd, events: POLLOUT, revents: 0 };
        let pr = unsafe { poll(&mut pfd, 1, ms) };
        if pr == 0 {
            return Err(Error::new(ErrorKind::TimedOut, "Unix socket connect timed out"));
        }
        if pr < 0 {
            return Err(Error::last_os_error());
        }
        let (mut so_err, mut len): (c_int, socklen_t) = (0, size_of::<c_int>() as socklen_t);
        if unsafe { getsockopt(fd, SOL_SOCKET, SO_ERROR, (&mut so_err as *mut c_int).cast(), &mut len) } != 0 {
            return Err(Error::last_os_error());
        }
        if so_err != 0 {
            return Err(Error::from_raw_os_error(so_err));
        }
    }
    s.set_nonblocking(false)?;
    if check_uid && !unix_peer_uid_matches(s.as_raw_fd(), uid) {
        return Err(Error::new(ErrorKind::PermissionDenied, "socket peer UID mismatch"));
    }
    let _ = (s.set_read_timeout(Some(timeout)), s.set_write_timeout(Some(timeout)));
    Ok(s)
}

pub fn try_exec_via_cc_daemon(home: &Path, project: &str, args: &[String]) -> Option<i32> {
    if skip_daemon(args) {
        return None;
    }
    let mut s = connect_uds_checked(&cc_socket_path(home), true, CLIENT_IO_TIMEOUT).ok()?;
    let mut r = BufReader::new(s.try_clone().ok()?);
    run_cc_client(&mut s, &mut r, project, args)
}
