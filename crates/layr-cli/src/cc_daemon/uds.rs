//! Unix domain socket transport for `layr-cc`.

use super::{
    CLIENT_IO_TIMEOUT, CcDaemonState, DEFAULT_MAX_PENDING, IDLE_READ_TIMEOUT, run_accept, run_cc_client, serve_cc_io, skip_daemon,
};
use anyhow::{Context, Result};
use std::fs;
use std::io::BufReader;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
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
    let direct = home.join(concat!("cc-", env!("CARGO_PKG_VERSION"), ".sock"));
    if direct.as_os_str().len() <= 96 {
        return direct;
    }
    let tag = &layr_objects::fsutil::sha256_hex(direct.as_os_str().as_encoded_bytes())[..16];
    let uid = unsafe { libc::geteuid() };
    std::env::temp_dir().join(format!("layr-cc-{uid}")).join(format!("{tag}.sock"))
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
    let my_uid = unsafe { libc::geteuid() };
    if let Some(p) = sock.parent() {
        fs::create_dir_all(p)?;
        if p.starts_with(std::env::temp_dir()) {
            let md = fs::symlink_metadata(p)?;
            if md.file_type().is_symlink() || !md.is_dir() || md.uid() != my_uid {
                anyhow::bail!("refusing untrusted cc socket directory {}", p.display());
            }
            fs::set_permissions(p, fs::Permissions::from_mode(0o700))?;
        }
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
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600)).context("set 0600 on layr-cc UDS")?;
    let (st, (tx, rx)) = (Arc::new(CcDaemonState::with_pending_cap(home, max_pending)), oneshot::channel());
    let ret = sock.clone();
    tokio::spawn(async move {
        run_accept(
            rx,
            || async { listener.accept().await.map(|(s, _)| s) },
            move |s| {
                let st = st.clone();
                async move {
                    use std::os::unix::io::AsRawFd;
                    if !peer_uid_matches_fd(s.as_raw_fd(), my_uid) {
                        return;
                    }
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

fn peer_uid_matches_fd(fd: std::os::unix::io::RawFd, uid: libc::uid_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        let (mut c, mut l) = (libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX }, size_of::<libc::ucred>() as _);
        unsafe {
            libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&mut c as *mut libc::ucred).cast(), &mut l) == 0
                && c.uid == uid
        }
    }
    #[cfg(target_os = "macos")]
    {
        let (mut u, mut g): (libc::uid_t, libc::gid_t) = (u32::MAX, u32::MAX);
        unsafe { libc::getpeereid(fd, &mut u, &mut g) == 0 && u == uid }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, uid);
        true
    }
}

fn peer_uid_matches(stream: &UnixStream, uid: libc::uid_t) -> bool {
    use std::os::unix::io::AsRawFd;
    peer_uid_matches_fd(stream.as_raw_fd(), uid)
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
    let mut s = UnixStream::connect(&sock).ok().filter(|s| peer_uid_matches(s, uid))?;
    let _ = (s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)), s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)));
    let mut r = BufReader::new(s.try_clone().ok()?);
    run_cc_client(&mut s, &mut r, project, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;

    #[test]
    fn peer_uid_matches_fd_accepts_self_and_rejects_other_uid() {
        let (a, _b) = UnixStream::pair().unwrap();
        let my_uid = unsafe { libc::geteuid() };
        assert!(peer_uid_matches_fd(a.as_raw_fd(), my_uid));
        assert!(!peer_uid_matches_fd(a.as_raw_fd(), my_uid.wrapping_add(1)));
    }
}
