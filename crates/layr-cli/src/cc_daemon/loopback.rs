//! Mutually authenticated loopback TCP transport for `layr-cc` on Windows (and unit tests on Unix).

use super::{CLIENT_IO_TIMEOUT, CcDaemonState, IDLE_READ_TIMEOUT, read_line_max, run_accept, run_cc_client, serve_cc_io};
use anyhow::{Context, Result};
use layr_net::{LocalLoopbackClient, pairing::constant_time_eq};
use layr_objects::fsutil::{open_nofollow, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_vec};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTH_LINE: usize = 512;
const MAX_ADDR_BYTES: u64 = 1024;
const TOKEN_HEX_LEN: usize = 64;
const NONCE_HEX_LEN: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct CcAddrState {
    pub(super) addr: String,
    pub(super) token: String,
}

#[derive(Serialize, Deserialize)]
struct AuthReq {
    auth: String,
    nonce: String,
}

#[derive(Serialize, Deserialize)]
struct AuthResp {
    auth: String,
}

pub fn cc_addr_path(home: &Path) -> PathBuf {
    home.join(concat!("cc-", env!("CARGO_PKG_VERSION"), ".addr"))
}

fn hex32() -> String {
    hex::encode(layr_objects::LayerKey::generate().0)
}

fn proof(domain: &[u8], token: &str, nonce: &str) -> String {
    sha256_hex(&[domain, token.as_bytes(), b"\0", nonce.as_bytes()].concat())
}

fn lock_addr(path: &Path) -> io::Result<File> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(p)?;
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path.with_extension("addr.lock"))?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(f),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out acquiring cc addr lock"));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

#[cfg(unix)]
pub(super) fn write_addr_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, bytes, "cc-addr", Some(0o600), true)
}

#[cfg(windows)]
mod win_acl {
    use anyhow::{Result, bail};
    use std::ffi::c_void;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;
    use std::ptr::null_mut;

    type Ptr = *mut c_void;
    #[repr(C)]
    struct TokenUser {
        sid: Ptr,
        _attrs: u32,
    }
    #[repr(C)]
    struct AclSize {
        count: u32,
        _used: u32,
        _free: u32,
    }
    struct DropPtr(Ptr, bool);
    impl Drop for DropPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    if self.1 {
                        CloseHandle(self.0);
                    } else {
                        LocalFree(self.0);
                    }
                }
            }
        }
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(p: Ptr, a: u32, t: *mut Ptr) -> i32;
        fn GetTokenInformation(t: Ptr, c: u32, buf: Ptr, len: u32, ret: *mut u32) -> i32;
        fn GetLengthSid(sid: Ptr) -> u32;
        fn EqualSid(a: Ptr, b: Ptr) -> i32;
        fn InitializeAcl(acl: Ptr, len: u32, rev: u32) -> i32;
        fn AddAccessAllowedAce(acl: Ptr, rev: u32, mask: u32, sid: Ptr) -> i32;
        fn SetSecurityInfo(h: Ptr, ty: u32, info: u32, o: Ptr, g: Ptr, d: Ptr, s: Ptr) -> u32;
        fn GetSecurityInfo(h: Ptr, ty: u32, info: u32, o: *mut Ptr, g: *mut Ptr, d: *mut Ptr, s: *mut Ptr, sd: *mut Ptr) -> u32;
        fn GetAclInformation(acl: Ptr, info: Ptr, len: u32, cls: u32) -> i32;
        fn GetAce(acl: Ptr, idx: u32, ace: *mut Ptr) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Ptr;
        fn CloseHandle(h: Ptr) -> i32;
        fn LocalFree(m: Ptr) -> Ptr;
    }

    fn current_sid() -> Result<(Vec<usize>, Ptr)> {
        let mut tok: Ptr = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), 0x0008, &mut tok) } == 0 {
            bail!("OpenProcessToken failed");
        }
        let _h = DropPtr(tok, true);
        let mut n = 0u32;
        unsafe { GetTokenInformation(tok, 1, null_mut(), 0, &mut n) };
        let mut buf = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        if n == 0 || unsafe { GetTokenInformation(tok, 1, buf.as_mut_ptr().cast(), n, &mut n) } == 0 {
            bail!("GetTokenInformation failed");
        }
        let sid = unsafe { (*buf.as_ptr().cast::<TokenUser>()).sid };
        if sid.is_null() {
            bail!("null user SID");
        }
        Ok((buf, sid))
    }

    pub(super) fn write_owner_only(path: &Path, bytes: &[u8]) -> Result<()> {
        let (_b, sid) = current_sid()?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".layr-cc-addr.tmp.{}.{}", std::process::id(), super::hex32()));
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .access_mode(0x0012_0116 | 0x0004_0000 | 0x0008_0000 | 0x0002_0000)
            .open(&tmp)?;
        let res = (|| -> Result<()> {
            let len = 16 + unsafe { GetLengthSid(sid) } as usize;
            let mut acl = vec![0u32; len.div_ceil(4)];
            let acl_bytes = (acl.len() * 4) as u32;
            if unsafe { InitializeAcl(acl.as_mut_ptr().cast(), acl_bytes, 2) } == 0
                || unsafe { AddAccessAllowedAce(acl.as_mut_ptr().cast(), 2, 0x001F_01FF, sid) } == 0
                || unsafe {
                    SetSecurityInfo(f.as_raw_handle(), 1, 0x8000_0005, sid, null_mut(), acl.as_mut_ptr().cast(), null_mut())
                } != 0
            {
                bail!("set owner-only DACL failed");
            }
            f.write_all(bytes)?;
            f.sync_all()?;
            Ok(())
        })();
        drop(f);
        if let Err(e) = res.and_then(|()| Ok(fs::rename(&tmp, path)?)) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(())
    }

    pub(super) fn verify_owner_and_dacl(file: &File) -> bool {
        let Ok((_b, me)) = current_sid() else { return false };
        let (mut owner, mut dacl, mut sd): (Ptr, Ptr, Ptr) = (null_mut(), null_mut(), null_mut());
        let rc =
            unsafe { GetSecurityInfo(file.as_raw_handle(), 1, 0x0005, &mut owner, null_mut(), &mut dacl, null_mut(), &mut sd) };
        let _sd = DropPtr(sd, false);
        if rc != 0 || owner.is_null() || dacl.is_null() || unsafe { EqualSid(owner, me) } == 0 {
            return false;
        }
        let mut info = AclSize { count: 0, _used: 0, _free: 0 };
        if unsafe { GetAclInformation(dacl, (&mut info as *mut AclSize).cast(), size_of::<AclSize>() as u32, 2) } == 0
            || info.count == 0
        {
            return false;
        }
        (0..info.count).all(|i| {
            let mut p: Ptr = null_mut();
            unsafe {
                GetAce(dacl, i, &mut p) != 0
                    && !p.is_null()
                    && *p.cast::<u8>() == 0
                    && EqualSid(p.cast::<u8>().add(8).cast(), me) != 0
            }
        })
    }
}

#[cfg(windows)]
pub(super) fn write_addr_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    win_acl::write_owner_only(path, bytes)
}

pub(super) fn read_addr_state(path: &Path) -> Option<CcAddrState> {
    let f = open_nofollow(path, false, false).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > MAX_ADDR_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid() != unsafe { libc::geteuid() } || (m.mode() & 0o077) != 0 {
            return None;
        }
    }
    #[cfg(windows)]
    if !win_acl::verify_owner_and_dacl(&f) {
        return None;
    }
    let mut text = String::new();
    f.take(MAX_ADDR_BYTES + 1).read_to_string(&mut text).ok()?;
    let st: CcAddrState = from_str(text.trim()).ok()?;
    let sa: SocketAddr = st.addr.parse().ok()?;
    (sa.ip().is_loopback()
        && sa.port() != 0
        && st.token.len() == TOKEN_HEX_LEN
        && st.token.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(st)
}

pub(super) fn remove_addr_state_if_owned(path: &Path, expected_token: &str) {
    let Ok(_lock) = lock_addr(path) else { return };
    if read_addr_state(path).is_some_and(|st| constant_time_eq(st.token.as_bytes(), expected_token.as_bytes())) {
        let _ = fs::remove_file(path);
    }
}

async fn auth_server_conn(stream: tokio::net::TcpStream, expected: Arc<String>, state: Arc<CcDaemonState>) {
    let (r, mut w) = stream.into_split();
    let mut reader = TokioBufReader::new(r);
    let ok = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut line = String::new();
        let n = read_line_max(&mut reader, &mut line, MAX_AUTH_LINE).await.ok()?;
        if n == 0 {
            return None;
        }
        let req = from_str::<AuthReq>(line.trim()).ok()?;
        if req.nonce.len() != NONCE_HEX_LEN
            || !req.nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || !constant_time_eq(req.auth.as_bytes(), proof(b"layr-cc-c2s\0", &expected, &req.nonce).as_bytes())
        {
            return None;
        }
        let mut out = to_vec(&AuthResp { auth: proof(b"layr-cc-s2c\0", &expected, &req.nonce) }).ok()?;
        out.push(b'\n');
        w.write_all(&out).await.ok()?;
        w.flush().await.ok()?;
        Some(())
    })
    .await;
    if matches!(ok, Ok(Some(()))) {
        serve_cc_io(reader, w, state, IDLE_READ_TIMEOUT).await;
    }
}

pub fn spawn_cc_loopback_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
    let addr_path = cc_addr_path(&home);
    let std_l = StdTcpListener::bind("127.0.0.1:0").context("bind layr-cc loopback TCP listener")?;
    let local_addr = std_l.local_addr().context("read layr-cc loopback addr")?;
    std_l.set_nonblocking(true).context("set layr-cc loopback nonblocking")?;
    let listener = TcpListener::from_std(std_l).context("adopt layr-cc loopback listener")?;
    let token = hex32();
    {
        let _lock = lock_addr(&addr_path)?;
        write_addr_bytes(&addr_path, &to_vec(&CcAddrState { addr: local_addr.to_string(), token: token.clone() })?)?;
    }
    let (state, (tx, rx), ret, exp) =
        (Arc::new(CcDaemonState::new(home)), oneshot::channel(), addr_path.clone(), Arc::new(token));
    tokio::spawn(async move {
        let srv_exp = exp.clone();
        run_accept(
            rx,
            || async {
                let (s, _) = listener.accept().await?;
                let _ = s.set_nodelay(true);
                Ok(s)
            },
            move |s| auth_server_conn(s, srv_exp.clone(), state.clone()),
        )
        .await;
        remove_addr_state_if_owned(&addr_path, &exp);
    });
    Ok((ret, tx))
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

fn write_all_deadline(s: &mut TcpStream, mut buf: &[u8], deadline: Instant) -> bool {
    while !buf.is_empty() {
        let Some(rem) = remaining(deadline) else { return false };
        if s.set_write_timeout(Some(rem)).is_err() {
            return false;
        }
        match s.write(buf) {
            Ok(0) => return false,
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    let Some(rem) = remaining(deadline) else { return false };
    s.set_write_timeout(Some(rem)).is_ok() && s.flush().is_ok()
}

fn read_line_deadline(r: &mut BufReader<TcpStream>, max: usize, deadline: Instant) -> Option<String> {
    let mut out = Vec::new();
    loop {
        let rem = remaining(deadline)?;
        r.get_ref().set_read_timeout(Some(rem)).ok()?;
        let avail = match r.fill_buf() {
            Ok([]) => return (!out.is_empty()).then(|| String::from_utf8(out).ok()).flatten(),
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let (take, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        if out.len() + take > max {
            return None;
        }
        out.extend_from_slice(&avail[..take]);
        r.consume(take);
        if done {
            return String::from_utf8(out).ok();
        }
    }
}

fn client_handshake(s: &mut TcpStream, r: &mut BufReader<TcpStream>, token: &str) -> bool {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let nonce = hex32()[..NONCE_HEX_LEN].to_string();
    let Ok(mut payload) = to_vec(&AuthReq { auth: proof(b"layr-cc-c2s\0", token, &nonce), nonce: nonce.clone() }) else {
        return false;
    };
    payload.push(b'\n');
    if !write_all_deadline(s, &payload, deadline) {
        return false;
    }
    let Some(line) = read_line_deadline(r, MAX_AUTH_LINE, deadline) else { return false };
    from_str::<AuthResp>(line.trim())
        .is_ok_and(|resp| constant_time_eq(resp.auth.as_bytes(), proof(b"layr-cc-s2c\0", token, &nonce).as_bytes()))
}

pub fn try_exec_via_cc_loopback(home: &Path, project: &str, args: &[String]) -> Option<i32> {
    if super::skip_daemon(args) {
        return None;
    }
    let st = read_addr_state(&cc_addr_path(home))?;
    let mut s = LocalLoopbackClient::new(HANDSHAKE_TIMEOUT, HANDSHAKE_TIMEOUT).ok()?.connect_stream(&st.addr).ok()?;
    let mut r = BufReader::new(s.try_clone().ok()?);
    if !client_handshake(&mut s, &mut r, &st.token) {
        return None;
    }
    let _ = (
        s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)),
        s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)),
        r.get_ref().set_read_timeout(Some(CLIENT_IO_TIMEOUT)),
    );
    run_cc_client(&mut s, &mut r, project, args)
}
