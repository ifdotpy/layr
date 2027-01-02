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

pub(super) fn spawn_cc_uds_server_with(
    home: PathBuf,
    max_pending: usize,
    idle_timeout: Duration,
) -> Result<(PathBuf, oneshot::Sender<()>)> {
    let sock = cc_socket_path(&home);
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p)?;
    }
    let _ = fs::remove_file(&sock);
    let bind_err = || format!("bind layr-cc UDS {}", sock.display());
    #[cfg(target_os = "linux")]
    let listener = {
        let s = tokio::net::UnixSocket::new_stream().context("create layr-cc UDS socket")?;
        s.set_permissions(tokio::net::unix::Permissions::from_mode(0o600)).context("set 0600 on layr-cc UDS")?;
        s.bind(&sock).with_context(bind_err)?;
        s.listen(u32::MAX).with_context(|| format!("listen layr-cc UDS {}", sock.display()))?
    };
    #[cfg(not(target_os = "linux"))]
    let listener = UnixListener::bind(&sock).with_context(bind_err)?;
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));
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

pub fn try_exec_via_cc_daemon(home: &Path, project: &str, args: &[String]) -> Option<i32> {
    if skip_daemon(args) {
        return None;
    }
    let sock = cc_socket_path(home);
    let uid = unsafe { libc::geteuid() };
    if fs::symlink_metadata(&sock).ok()?.uid() != uid {
        return None;
    }
    let mut s = UnixStream::connect(&sock).ok().filter(|s| layr_objects::fsutil::unix_peer_uid_matches(s.as_raw_fd(), uid))?;
    let _ = (s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)), s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)));
    let mut r = BufReader::new(s.try_clone().ok()?);
    run_cc_client(&mut s, &mut r, project, args)
}
