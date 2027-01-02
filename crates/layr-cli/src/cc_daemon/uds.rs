//! Unix domain socket transport for `layr-cc`.

use super::{
    CLIENT_IO_TIMEOUT, CcDaemonState, DEFAULT_MAX_PENDING, IDLE_READ_TIMEOUT, run_accept, run_cc_client, serve_cc_io, skip_daemon,
};
use anyhow::{Context, Result};
use std::fs;
use std::io::BufReader;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::BufReader as TokioBufReader;
#[cfg(not(target_os = "linux"))]
use tokio::net::UnixListener;
use tokio::sync::oneshot;

/// Select the release-versioned IPC path (shortening Unix socket paths for macOS's 104-byte limit).
pub(super) fn cc_socket_path(home: &Path) -> PathBuf {
    layr_objects::fsutil::short_uds_path(home, concat!("cc-", env!("CARGO_PKG_VERSION"), ".sock"), "layr-cc")
}

pub fn spawn_cc_uds_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
    spawn_cc_uds_server_with(home, DEFAULT_MAX_PENDING, IDLE_READ_TIMEOUT)
}

/// Bind a `0600` owner-only Unix domain listener atomically (removing any stale socket first).
pub(crate) fn bind_uds_0600(sock: &Path, label: &str, backlog: u32) -> Result<tokio::net::UnixListener> {
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p)?;
    }
    let _ = fs::remove_file(sock);
    let bind_err = || format!("bind {label} {}", sock.display());
    #[cfg(target_os = "linux")]
    let listener = {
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
    let (st, (tx, rx)) = (Arc::new(CcDaemonState::with_pending_cap(home, max_pending)), oneshot::channel());
    let ret = sock.clone();
    tokio::spawn(async move {
        run_accept(
            rx,
            || async { listener.accept().await.map(|(s, _)| s) },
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

/// Connect to a local Unix stream socket, optionally verifying both socket inode UID and kernel
/// peer credentials (`SO_PEERCRED`/`getpeereid`) match our effective UID.
pub(crate) fn connect_uds_checked(sock: &Path, check_uid: bool, timeout: Duration) -> std::io::Result<UnixStream> {
    use std::io::{Error, ErrorKind::PermissionDenied};
    let uid = unsafe { libc::geteuid() };
    if check_uid && fs::symlink_metadata(sock)?.uid() != uid {
        return Err(Error::new(PermissionDenied, "socket owned by another UID"));
    }
    #[expect(clippy::disallowed_methods)]
    let s = UnixStream::connect(sock)?;
    if check_uid && !layr_objects::fsutil::unix_peer_uid_matches(s.as_raw_fd(), uid) {
        return Err(Error::new(PermissionDenied, "socket peer UID mismatch"));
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
