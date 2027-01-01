//! Local compiler cache IPC for `layr-cc` (UDS on Unix, authenticated loopback TCP on Windows).

#[cfg(any(windows, test))]
mod loopback;

use anyhow::Result;
use layr_cache::{ActionCache, ActionCacheRemote, ActionExecCtx, ActionLookupOutcome, PreparedCompileMiss};
use layr_core::Repo;
use layr_net::PeerActionCache;
use layr_objects::fsutil::{unpoison, user_exec_cmd};
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_vec};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::sync::{Semaphore, oneshot};
use tokio::task::spawn_blocking;

const PROJECT_CACHE_TTL: Duration = Duration::from_secs(30);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_INFLIGHT_REMOTE_PUTS: usize = 8;
const MAX_CONCURRENT_CONNS: usize = 256;
const MAX_REQ_LINE_BYTES: usize = 16 * 1024 * 1024;
const ACCEPT_ERR_BACKOFF: Duration = Duration::from_millis(25);

/// Select the release-versioned IPC path (shortening Unix socket paths for macOS's 104-byte limit).
#[cfg(unix)]
pub fn cc_socket_path(home: &std::path::Path) -> PathBuf {
    let direct = home.join(concat!("cc-", env!("CARGO_PKG_VERSION"), ".sock"));
    if direct.as_os_str().len() <= 96 {
        return direct;
    }
    let tag = &layr_objects::fsutil::sha256_hex(direct.as_os_str().as_encoded_bytes())[..16];
    std::env::temp_dir().join(format!("layr-cc-{tag}.sock"))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CcReq {
    Lookup { project: String, args: Vec<String>, ctx: ActionExecCtx, local_only: bool },
    Store { project: String, prepared: Box<PreparedCompileMiss>, local_only: bool },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum CcResp {
    Hit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        degraded: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_includes: Option<String>,
    },
    Miss {
        prepared: Box<PreparedCompileMiss>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        degraded: Option<String>,
    },
    Passthrough {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        degraded: Option<String>,
        reason: String,
    },
    Stored {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        degraded: Option<String>,
    },
    Error {
        message: String,
    },
}

use CcReq::*;
use CcResp::*;

struct CachedProject {
    repo: Repo,
    remote: Option<Arc<PeerActionCache>>,
    loaded_at: Instant,
}

struct CcDaemonState {
    home: PathBuf,
    projects: Mutex<HashMap<String, Arc<CachedProject>>>,
    remote_put_slots: Arc<Semaphore>,
}

impl CcDaemonState {
    fn new(home: PathBuf) -> Self {
        Self { home, projects: Mutex::new(HashMap::new()), remote_put_slots: Arc::new(Semaphore::new(MAX_INFLIGHT_REMOTE_PUTS)) }
    }

    fn get_or_open(&self, project: &str) -> Result<Arc<CachedProject>> {
        if let Some(e) = unpoison(self.projects.lock()).get(project).filter(|e| e.loaded_at.elapsed() < PROJECT_CACHE_TTL) {
            return Ok(e.clone());
        }
        let repo = Repo::open(&self.home, project)?;
        let remote = PeerActionCache::from_repo_ignoring_env(&repo).ok().flatten().map(Arc::new);
        let entry = Arc::new(CachedProject { repo, remote, loaded_at: Instant::now() });
        unpoison(self.projects.lock()).insert(project.into(), entry.clone());
        Ok(entry)
    }
}

pub(super) fn skip_daemon(args: &[String]) -> bool {
    args.is_empty() || layr_cache::env_flag("LAYR_CC_NO_DAEMON")
}

fn handle_request(state: &Arc<CcDaemonState>, req: CcReq) -> CcResp {
    use ActionLookupOutcome::*;
    let (project, local) = match &req {
        Lookup { project, local_only, .. } | Store { project, local_only, .. } => (project.as_str(), *local_only),
    };
    let entry = match state.get_or_open(project) {
        Ok(e) => e,
        Err(e) => return Error { message: e.to_string() },
    };
    let rem = (!local).then_some(entry.remote.as_deref()).flatten();
    let degraded = rem.and_then(|r| r.take_degraded_notice());
    match req {
        Lookup { args, ctx, .. } => {
            match ActionCache::lookup_in_ctx(&entry.repo.pool, &entry.repo.db, &args, &ctx, rem.map(|r| r as _)) {
                Ok(Hit { show_includes, .. }) => CcResp::Hit { degraded, show_includes },
                Ok(Miss(prepared)) => CcResp::Miss { prepared, degraded },
                Ok(Passthrough { reason }) => CcResp::Passthrough { degraded, reason },
                Err(e) => Error { message: e.to_string() },
            }
        }
        Store { prepared, .. } => match ActionCache::store_prepared(&entry.repo.pool, &entry.repo.db, &prepared) {
            Ok(Some((key, oid, payload))) => {
                if !local
                    && let Some(r) = entry.remote.clone().filter(|r| r.has_writable_peer())
                    && let Ok(p) = state.remote_put_slots.clone().try_acquire_owned()
                {
                    spawn_blocking(move || {
                        let _p = p;
                        ActionCache::record_remote_errors(&entry.repo.db, &r.put_action(&key, &oid, &payload));
                    });
                }
                Stored { degraded }
            }
            Ok(None) => Stored { degraded: None },
            Err(e) => Error { message: e.to_string() },
        },
    }
}

async fn read_line_max<R: AsyncRead + Unpin>(r: &mut TokioBufReader<R>, buf: &mut String, max: usize) -> io::Result<usize> {
    let n = r.take(max as u64 + 1).read_line(buf).await?;
    if n > max { Err(io::Error::new(io::ErrorKind::InvalidData, "line too long")) } else { Ok(n) }
}

async fn run_accept<S: Send + 'static, F: Future<Output = io::Result<S>>, H: Future<Output = ()> + Send + 'static>(
    mut shutdown: oneshot::Receiver<()>,
    mut accept: impl FnMut() -> F,
    handle: impl Fn(S) -> H + Clone + Send + 'static,
) {
    let conns = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            res = accept() => match res {
                Ok(s) => if let Ok(p) = conns.clone().try_acquire_owned() {
                    let h = handle.clone();
                    tokio::spawn(async move { let _p = p; h(s).await; });
                }
                Err(_) => tokio::select! { _ = &mut shutdown => break, _ = tokio::time::sleep(ACCEPT_ERR_BACKOFF) => {} },
            }
        }
    }
}

async fn serve_cc_io<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut reader: TokioBufReader<R>,
    mut writer: W,
    state: Arc<CcDaemonState>,
) {
    let mut line = String::new();
    while matches!(read_line_max(&mut reader, &mut line, MAX_REQ_LINE_BYTES).await, Ok(n) if n > 0) {
        let trimmed = line.trim();
        let resp = if trimmed.is_empty() {
            line.clear();
            continue;
        } else {
            match from_str::<CcReq>(trimmed) {
                Ok(req) => {
                    let st = state.clone();
                    spawn_blocking(move || handle_request(&st, req))
                        .await
                        .unwrap_or_else(|e| Error { message: format!("daemon worker panic: {e}") })
                }
                Err(e) => Error { message: format!("invalid request json: {e}") },
            }
        };
        line.clear();
        if let Ok(mut out) = to_vec(&resp) {
            out.push(b'\n');
            if writer.write_all(&out).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    }
}

fn run_real_compiler(args: &[String]) -> i32 {
    args.split_first().map_or(1, |(cc, rest)| user_exec_cmd(cc).args(rest).status().map_or(1, |s| s.code().unwrap_or(1)))
}

fn run_cc_client<S: Read + Write>(s: &mut S, r: &mut BufReader<S>, project: &str, args: &[String]) -> Option<i32> {
    let mut send = |req: &CcReq| {
        let mut p = to_vec(req).ok()?;
        p.push(b'\n');
        s.write_all(&p).and_then(|()| s.flush()).ok()?;
        let mut line = String::new();
        (r.read_line(&mut line).ok()? > 0).then(|| from_str::<CcResp>(line.trim()).ok()).flatten()
    };
    let local_only = layr_cache::env_flag("LAYR_CC_LOCAL_ONLY");
    let deg = |m: Option<String>| m.into_iter().for_each(|m| eprintln!("{m}"));
    let store_req = match send(&Lookup {
        project: project.into(),
        args: args.to_vec(),
        ctx: ActionExecCtx::from_current_process(),
        local_only,
    })? {
        Hit { degraded, show_includes } => {
            deg(degraded);
            if let Some(t) = show_includes {
                layr_cache::emit_show_includes(&t);
            }
            return Some(0);
        }
        Passthrough { degraded, reason } => {
            deg(degraded);
            layr_cache::explain_passthrough(&reason);
            return Some(run_real_compiler(args));
        }
        Miss { prepared, degraded } => {
            deg(degraded);
            Store { project: project.into(), prepared, local_only }
        }
        _ => return None,
    };
    let code = run_real_compiler(args);
    if code == 0
        && let Some(Stored { degraded }) = send(&store_req)
    {
        deg(degraded);
    }
    Some(code)
}

#[cfg(unix)]
mod unix_imp {
    use super::*;
    use anyhow::Context;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    #[cfg(not(target_os = "linux"))]
    use tokio::net::UnixListener;

    pub fn spawn_cc_uds_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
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
        let (st, (tx, rx)) = (Arc::new(CcDaemonState::new(home)), oneshot::channel());
        let ret = sock.clone();
        tokio::spawn(async move {
            run_accept(
                rx,
                || async { listener.accept().await.map(|(s, _)| s) },
                move |s| {
                    let st = st.clone();
                    async move {
                        let (r, w) = s.into_split();
                        serve_cc_io(TokioBufReader::new(r), w, st).await;
                    }
                },
            )
            .await;
            let _ = fs::remove_file(&sock);
        });
        Ok((ret, tx))
    }

    fn peer_uid_matches(stream: &UnixStream, uid: libc::uid_t) -> bool {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let (mut c, mut l) = (libc::ucred { pid: 0, uid: u32::MAX, gid: u32::MAX }, size_of::<libc::ucred>() as _);
            unsafe {
                libc::getsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut c as *mut libc::ucred).cast(),
                    &mut l,
                ) == 0
                    && c.uid == uid
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::io::AsRawFd;
            let (mut u, mut g): (libc::uid_t, libc::gid_t) = (u32::MAX, u32::MAX);
            unsafe { libc::getpeereid(stream.as_raw_fd(), &mut u, &mut g) == 0 && u == uid }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (stream, uid);
            true
        }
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
}

#[cfg(unix)]
pub use unix_imp::{spawn_cc_uds_server, try_exec_via_cc_daemon};

#[cfg(windows)]
pub use loopback::{spawn_cc_loopback_server as spawn_cc_uds_server, try_exec_via_cc_loopback as try_exec_via_cc_daemon};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    #[test]
    fn cc_socket_includes_the_layr_release() {
        let home = Path::new("home");
        assert_eq!(cc_socket_path(home), home.join(format!("cc-{}.sock", env!("CARGO_PKG_VERSION"))));
    }

    #[test]
    fn cc_socket_shortens_the_versioned_path_for_long_homes() {
        let home = PathBuf::from("a".repeat(100));
        let full = home.join(format!("cc-{}.sock", env!("CARGO_PKG_VERSION")));
        let tag = &layr_objects::fsutil::sha256_hex(full.as_os_str().as_encoded_bytes())[..16];
        assert_eq!(cc_socket_path(&home), std::env::temp_dir().join(format!("layr-cc-{tag}.sock")));
    }

    #[test]
    fn cc_daemon_uds_roundtrip_miss_store_and_direct_hit() {
        let Some(real_cc) = ["clang", "cc", "gcc", r"C:\Program Files\LLVM\bin\clang.exe", "clang.exe"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().is_ok_and(|o| o.status.success()))
        else {
            return;
        };
        let home = std::env::temp_dir().join(format!("layr-cc-uds-home-{}", uuid::Uuid::now_v7().simple()));
        let work = std::env::temp_dir().join(format!("layr-cc-uds-work-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let repo = Repo::init(&home, "demo").unwrap();
        let (src, out, dep) = (work.join("u.c"), work.join("u.o"), work.join("u.d"));
        fs::write(&src, b"int square(int x) { return x * x; }\n").unwrap();
        let args = vec![
            real_cc.into(),
            "-MD".into(),
            "-MF".into(),
            dep.to_string_lossy().into(),
            "-c".into(),
            src.to_string_lossy().into(),
            "-o".into(),
            out.to_string_lossy().into(),
        ];
        assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), None);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (sock_path, shutdown_tx) = rt.block_on(async { spawn_cc_uds_server(home.clone()) }).unwrap();
        assert!(sock_path.exists());
        assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), Some(0));
        let obj1 = fs::read(&out).unwrap();
        let _ = fs::remove_file(&out);
        let _ = fs::remove_file(&dep);
        assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), Some(0));
        assert_eq!(fs::read(&out).unwrap(), obj1);
        assert!(dep.is_file());
        let mut unsupported = args.clone();
        unsupported.insert(1, "-fno-new-unknown-flag-for-test".into());
        assert!(try_exec_via_cc_daemon(&home, "demo", &unsupported).is_some());
        let stats = ActionCache::stats(&repo.db).unwrap();
        assert_eq!((stats.misses, stats.hits, stats.direct_hits, stats.passthroughs), (1, 1, 1, 1));
        assert_eq!(stats.passthrough_reasons.get("unsupported flag -fno-new-unknown-flag-for-test"), Some(&1));
        let _ = shutdown_tx.send(());
        drop(rt);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::loopback::{
        CcAddrState, cc_addr_path, read_addr_state, remove_addr_state_if_owned, spawn_cc_loopback_server,
        try_exec_via_cc_loopback,
    };
    use super::*;
    use std::fs;
    use std::net::{TcpListener as StdTcpListener, TcpStream};
    use std::path::Path;

    #[test]
    fn read_addr_state_rejects_bad_entries_symlinks_and_loose_modes() {
        let dir = std::env::temp_dir().join(format!("layr-cc-addr-test-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = cc_addr_path(&dir);
        let good_tok = "a".repeat(64);
        assert!(read_addr_state(&path).is_none());
        for bad in [
            "not json".to_string(),
            format!(r#"{{"addr":"0.0.0.0:1234","token":"{good_tok}"}}"#),
            format!(r#"{{"addr":"192.168.1.1:1234","token":"{good_tok}"}}"#),
            format!(r#"{{"addr":"127.0.0.1:0","token":"{good_tok}"}}"#),
            r#"{"addr":"127.0.0.1:1234","token":"short"}"#.to_string(),
            format!(r#"{{"addr":"127.0.0.1:1234","token":"{}"}}"#, "z".repeat(64)),
        ] {
            loopback::write_addr_bytes(&path, bad.as_bytes()).unwrap();
            assert!(read_addr_state(&path).is_none(), "should reject {bad}");
        }
        #[cfg(windows)]
        {
            let plain = dir.join("inherited.addr");
            fs::write(&plain, format!(r#"{{"addr":"127.0.0.1:54321","token":"{good_tok}"}}"#)).unwrap();
            assert!(read_addr_state(&plain).is_none(), "should reject file with inherited Windows ACL");
            loopback::write_addr_bytes(&plain, format!(r#"{{"addr":"127.0.0.1:54321","token":"{good_tok}"}}"#).as_bytes())
                .unwrap();
            assert_eq!(read_addr_state(&plain).unwrap().addr, "127.0.0.1:54321");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let target = dir.join("real.addr");
            let valid = format!(r#"{{"addr":"127.0.0.1:54321","token":"{good_tok}"}}"#);
            fs::write(&target, &valid).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_addr_state(&target).is_none(), "should reject 0644 addr file");
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(read_addr_state(&target).unwrap().addr, "127.0.0.1:54321");
            let _ = fs::remove_file(&path);
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(read_addr_state(&path).is_none(), "should reject symlink");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_roundtrip_mutual_auth_timeout_and_owned_cleanup() {
        let Some(real_cc) = ["clang", "cc", "gcc", r"C:\Program Files\LLVM\bin\clang.exe", "clang.exe"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().is_ok_and(|o| o.status.success()))
        else {
            return;
        };
        let home = std::env::temp_dir().join(format!("layr-cc-lb-home-{}", uuid::Uuid::now_v7().simple()));
        let work = std::env::temp_dir().join(format!("layr-cc-lb-work-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let repo = Repo::init(&home, "demo").unwrap();
        let (src, out, dep) = (work.join("lb.c"), work.join("lb.o"), work.join("lb.d"));
        fs::write(&src, b"int cube(int x) { return x * x * x; }\n").unwrap();
        let args = vec![
            real_cc.into(),
            "-MD".into(),
            "-MF".into(),
            dep.to_string_lossy().into(),
            "-c".into(),
            src.to_string_lossy().into(),
            "-o".into(),
            out.to_string_lossy().into(),
        ];

        assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), None);
        let addr_path = cc_addr_path(&home);
        let write_owner_addr = |p: &Path, st: &CcAddrState| {
            let bytes = to_vec(st).unwrap();
            loopback::write_addr_bytes(p, &bytes).unwrap();
        };

        for mode in ["fake_hit", "reflect"] {
            let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            write_owner_addr(&addr_path, &CcAddrState { addr: addr.to_string(), token: "b".repeat(64) });
            let t = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let reply = if mode == "fake_hit" {
                    r#"{"status":"hit"}"#.to_string() + "\n"
                } else {
                    let v: serde_json::Value = from_str(line.trim()).unwrap();
                    format!(r#"{{"auth":"{}"}}"#, v["auth"].as_str().unwrap()) + "\n"
                };
                let _ = s.write_all(reply.as_bytes());
            });
            assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), None, "squatter mode {mode} must fail");
            let _ = t.join();
        }

        {
            let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            write_owner_addr(&addr_path, &CcAddrState { addr: addr.to_string(), token: "c".repeat(64) });
            let _hold = std::thread::spawn(move || {
                let _conn = listener.accept();
                std::thread::sleep(Duration::from_secs(4));
            });
            let t0 = Instant::now();
            assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), None);
            assert!(t0.elapsed() < Duration::from_secs(6), "silent listener stalled for {:?}", t0.elapsed());
        }

        // P3-1: slow 1-byte/sec trickle server must hit the single 2s overall handshake deadline.
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            write_owner_addr(&addr_path, &CcAddrState { addr: addr.to_string(), token: "d".repeat(64) });
            let stop = Arc::new(AtomicBool::new(false));
            let stop_t = stop.clone();
            let trickle = std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let _ = s.write_all(b"{");
                    for _ in 0..10 {
                        if stop_t.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(900));
                        if s.write_all(b" ").is_err() {
                            break;
                        }
                    }
                }
            });
            let t0 = Instant::now();
            assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), None);
            let elapsed = t0.elapsed();
            stop.store(true, Ordering::Relaxed);
            let _ = trickle.join();
            assert!(elapsed < Duration::from_secs(4), "slow trickle bypassed overall deadline: {elapsed:?}");
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (path, shutdown_tx) = rt.block_on(async { spawn_cc_loopback_server(home.clone()) }).unwrap();
        let state = read_addr_state(&path).unwrap();
        assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), Some(0));
        let obj1 = fs::read(&out).unwrap();
        let _ = fs::remove_file(&out);
        let _ = fs::remove_file(&dep);
        assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), Some(0));
        assert_eq!(fs::read(&out).unwrap(), obj1);
        assert!(dep.is_file());
        let stats = ActionCache::stats(&repo.db).unwrap();
        assert_eq!((stats.misses, stats.hits, stats.direct_hits), (1, 1, u64::from(cfg!(unix))));

        for payload in [format!(r#"{{"auth":"{}","nonce":"{}"}}"#, "0".repeat(64), "1".repeat(32)), "a".repeat(1024)] {
            let mut s = TcpStream::connect(&state.addr).unwrap();
            let _ = s.write_all(payload.as_bytes()).and_then(|()| s.write_all(b"\n"));
            let mut out = String::new();
            match BufReader::new(s).read_line(&mut out) {
                Ok(0) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                other => panic!("expected EOF or ConnectionReset, got {other:?} (buf={out:?})"),
            }
        }
        {
            let s = TcpStream::connect(&state.addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut out = String::new();
            match BufReader::new(s).read_line(&mut out) {
                Ok(0) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                other => panic!("expected EOF or ConnectionReset, got {other:?} (buf={out:?})"),
            }
        }
        let _ = fs::remove_file(&out);
        assert_eq!(try_exec_via_cc_loopback(&home, "demo", &args), Some(0));
        assert!(out.is_file());

        remove_addr_state_if_owned(&path, &"f".repeat(64));
        assert!(path.exists());
        let _ = shutdown_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        while path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!path.exists(), "shutdown must remove owned addr file");

        drop(rt);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }
}
