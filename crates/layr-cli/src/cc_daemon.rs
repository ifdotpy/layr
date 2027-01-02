//! Local compiler cache IPC for `layr-cc` (UDS on Unix, authenticated loopback TCP on Windows).

#[cfg(any(windows, test))]
mod loopback;
#[cfg(unix)]
pub(crate) mod uds;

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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::spawn_blocking;

const PROJECT_CACHE_TTL: Duration = Duration::from_secs(30);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(120);
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_INFLIGHT_REMOTE_PUTS: usize = 8;
const DEFAULT_MAX_PENDING: usize = 256;
const MAX_CONCURRENT_CONNS: usize = 256;
const MAX_REQ_LINE_BYTES: usize = 16 * 1024 * 1024;
const ACCEPT_ERR_BACKOFF: Duration = Duration::from_millis(25);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum CcOp {
    Lookup {
        args: Vec<String>,
        ctx: ActionExecCtx,
        #[serde(default)]
        defer_prepared: bool,
    },
    Store {
        #[serde(default)]
        prepared: Option<Box<PreparedCompileMiss>>,
    },
    StoreV2,
}

#[derive(Serialize, Deserialize)]
struct CcReq {
    project: String,
    local_only: bool,
    #[serde(flatten)]
    op: CcOp,
}

use CcOp::*;

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum CcStatus {
    Hit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        show_includes: Option<String>,
    },
    Miss {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prepared: Option<Box<PreparedCompileMiss>>,
    },
    Passthrough {
        reason: String,
    },
    Stored,
    Error {
        message: String,
    },
}

#[derive(Serialize, Deserialize)]
struct CcResp {
    #[serde(flatten)]
    kind: CcStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    degraded: Option<String>,
}

use CcStatus::*;

fn reply(kind: CcStatus, degraded: Option<String>) -> CcResp {
    CcResp { kind, degraded }
}

fn err_resp(message: impl Into<String>) -> CcResp {
    reply(Error { message: message.into() }, None)
}

type PendingMiss = (String, Box<PreparedCompileMiss>, OwnedSemaphorePermit);

struct CachedProject {
    repo: Repo,
    remote: Option<Arc<PeerActionCache>>,
    loaded_at: Instant,
}

struct CcDaemonState {
    home: PathBuf,
    projects: Mutex<HashMap<String, Arc<CachedProject>>>,
    remote_put_slots: Arc<Semaphore>,
    pending_slots: Arc<Semaphore>,
}

impl CcDaemonState {
    #[cfg(any(windows, test))]
    pub(super) fn new(home: PathBuf) -> Self {
        Self::with_pending_cap(home, DEFAULT_MAX_PENDING)
    }

    pub(super) fn with_pending_cap(home: PathBuf, max_pending: usize) -> Self {
        Self {
            home,
            projects: Mutex::new(HashMap::new()),
            remote_put_slots: Arc::new(Semaphore::new(MAX_INFLIGHT_REMOTE_PUTS)),
            pending_slots: Arc::new(Semaphore::new(max_pending)),
        }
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

fn handle_request(state: &Arc<CcDaemonState>, req: CcReq, pending: &mut Option<PendingMiss>) -> CcResp {
    let _bank = layr_objects::cost::enter_bank(layr_objects::cost::Bank::Cc);
    layr_objects::cost::inc(layr_objects::cost::Cost::Served);
    let CcReq { project, local_only, op } = req;
    let entry = match state.get_or_open(&project) {
        Ok(e) => e,
        Err(e) => return err_resp(e.to_string()),
    };
    let remote = (!local_only).then(|| entry.remote.as_deref()).flatten();
    let prepared = match op {
        Lookup { args, ctx, defer_prepared } => {
            *pending = None;
            let out = ActionCache::lookup_in_ctx(
                &entry.repo.pool,
                &entry.repo.db,
                &args,
                &ctx,
                remote.map(|r| r as &dyn ActionCacheRemote),
            );
            let deg = remote.and_then(|r| r.take_degraded_notice());
            return match out {
                Ok(ActionLookupOutcome::Hit { show_includes, .. }) => reply(Hit { show_includes }, deg),
                Ok(ActionLookupOutcome::Miss(p)) => {
                    if defer_prepared && let Ok(permit) = state.pending_slots.clone().try_acquire_owned() {
                        *pending = Some((project, p, permit));
                        reply(Miss { prepared: None }, deg)
                    } else {
                        reply(Miss { prepared: Some(p) }, deg)
                    }
                }
                Ok(ActionLookupOutcome::Passthrough { reason }) => reply(Passthrough { reason }, deg),
                Err(e) => err_resp(e.to_string()),
            };
        }
        Store { prepared } => prepared,
        StoreV2 => None,
    };
    let Some(prepared) = prepared.or_else(|| pending.take().filter(|x| x.0 == project).map(|x| x.1)) else {
        return err_resp("missing prepared compile state");
    };
    match ActionCache::store_prepared(&entry.repo.pool, &entry.repo.db, &prepared) {
        Ok(Some((key, oid, payload))) => {
            let deg = remote.and_then(|r| r.take_degraded_notice());
            if !local_only
                && let Some(rem) = entry.remote.clone().filter(|r| r.has_writable_peer())
                && let Ok(permit) = state.remote_put_slots.clone().try_acquire_owned()
            {
                let bg = entry.clone();
                let flight = layr_objects::cost::enter_in_flight();
                spawn_blocking(move || {
                    let _permit = permit;
                    let _flight = flight;
                    let _bank = layr_objects::cost::enter_bank(layr_objects::cost::Bank::Cc);
                    ActionCache::record_remote_errors(&bg.repo.db, &rem.put_action(&key, &oid, &payload));
                });
            }
            reply(Stored, deg)
        }
        Ok(None) => reply(Stored, None),
        Err(e) => err_resp(e.to_string()),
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
    idle_timeout: Duration,
) {
    let mut line = String::new();
    let (mut pending, mut waiting_store) = (None, false);
    loop {
        let read_res = if waiting_store {
            Ok(read_line_max(&mut reader, &mut line, MAX_REQ_LINE_BYTES).await)
        } else {
            tokio::time::timeout(idle_timeout, read_line_max(&mut reader, &mut line, MAX_REQ_LINE_BYTES)).await
        };
        if !matches!(read_res, Ok(Ok(n)) if n > 0) {
            break;
        }
        let trimmed = line.trim();
        let resp = if trimmed.is_empty() {
            line.clear();
            continue;
        } else {
            match from_str::<CcReq>(trimmed) {
                Ok(req) => {
                    let st = state.clone();
                    let mut p = pending.take();
                    let (r, next) = spawn_blocking(move || {
                        let r = handle_request(&st, req, &mut p);
                        (r, p)
                    })
                    .await
                    .unwrap_or_else(|e| (err_resp(format!("daemon worker panic: {e}")), None));
                    pending = next;
                    r
                }
                Err(e) => {
                    pending = None;
                    err_resp(format!("invalid request json: {e}"))
                }
            }
        };
        line.clear();
        waiting_store = matches!(resp.kind, Miss { .. });
        if let Ok(mut out) = to_vec(&resp) {
            out.push(b'\n');
            if writer.write_all(&out).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    }
}

#[expect(clippy::disallowed_methods)]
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
    let project = project.to_string();
    let local_only = layr_cache::env_flag("LAYR_CC_LOCAL_ONLY");
    let req = |op| CcReq { project: project.clone(), local_only, op };
    let resp = send(&req(Lookup { args: args.to_vec(), ctx: ActionExecCtx::from_current_process(), defer_prepared: true }))?;
    if let Some(m) = resp.degraded {
        eprintln!("{m}");
    }
    let prepared = match resp.kind {
        Hit { show_includes } => {
            if let Some(t) = show_includes {
                layr_cache::emit_show_includes(&t);
            }
            return Some(0);
        }
        Passthrough { reason } => {
            layr_cache::explain_passthrough(&reason);
            return Some(run_real_compiler(args));
        }
        Miss { prepared } => prepared,
        _ => return None,
    };
    let code = run_real_compiler(args);
    if code == 0 {
        match send(&req(if prepared.is_some() { Store { prepared } } else { StoreV2 })) {
            Some(CcResp { kind: Stored, degraded: Some(m) }) => eprintln!("{m}"),
            Some(CcResp { kind: Stored, .. }) => {}
            Some(CcResp { kind: Error { message }, .. }) => eprintln!("layr-cc: daemon store failed: {message}"),
            _ => eprintln!("layr-cc: daemon store failed: connection closed"),
        }
    }
    Some(code)
}

#[cfg(unix)]
pub use uds::{spawn_cc_uds_server, try_exec_via_cc_daemon};

#[cfg(windows)]
pub use loopback::{spawn_cc_loopback_server as spawn_cc_uds_server, try_exec_via_cc_loopback as try_exec_via_cc_daemon};

#[cfg(all(test, unix))]
mod tests {
    use super::uds::{cc_socket_path, spawn_cc_uds_server_with};
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
    use std::path::Path;
    use std::time::Duration;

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

    #[test]
    fn cc_daemon_legacy_store_and_store_v2_skew_fallback_work() {
        let Some(real_cc) = ["clang", "cc", "gcc"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
        else {
            return;
        };
        let home = std::env::temp_dir().join(format!("layr-cc-skew-home-{}", uuid::Uuid::now_v7().simple()));
        let work = std::env::temp_dir().join(format!("layr-cc-skew-work-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let repo = Repo::init(&home, "demo").unwrap();
        let (src, out) = (work.join("s.c"), work.join("s.o"));
        fs::write(&src, b"int f(void) { return 9; }\n").unwrap();
        let args =
            vec![real_cc.to_string(), "-c".into(), src.to_string_lossy().to_string(), "-o".into(), out.to_string_lossy().into()];

        // Part 1: legacy client (no defer_prepared, sends Store with prepared: Some(...)) against new server.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (sock_path, shutdown_tx) = rt.block_on(async { spawn_cc_uds_server(home.clone()) }).unwrap();
        let mut s = StdUnixStream::connect(&sock_path).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let ctx = layr_cache::ActionExecCtx { cwd: work.clone(), ..layr_cache::ActionExecCtx::from_current_process() };
        let req = serde_json::json!({"op":"lookup","project":"demo","args":args,"ctx":ctx,"local_only":false});
        writeln!(s, "{req}").unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        let miss: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(miss["status"], "miss");
        assert!(miss["prepared"].is_object(), "legacy lookup must receive prepared payload");
        assert!(std::process::Command::new(&args[0]).args(&args[1..]).status().unwrap().success());
        let store = serde_json::json!({"op":"store","project":"demo","prepared":miss["prepared"],"local_only":false});
        writeln!(s, "{store}").unwrap();
        line.clear();
        r.read_line(&mut line).unwrap();
        let stored: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(stored["status"], "stored");
        assert_eq!(ActionCache::stats(&repo.db).unwrap().stored_entries, 1);
        drop(r);
        drop(s);
        let _ = shutdown_tx.send(());
        drop(rt);
        let _ = fs::remove_file(&sock_path);

        // Part 2: mock old 2.24.3 daemon (returns prepared in Miss, rejects store_v2 with Error).
        let home2 = std::env::temp_dir().join(format!("layr-cc-oldd-home-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&home2).unwrap();
        let repo2 = Repo::init(&home2, "demo").unwrap();
        let sock2 = cc_socket_path(&home2);
        let listener = StdUnixListener::bind(&sock2).unwrap();
        let srv = std::thread::spawn(move || {
            for conn in listener.incoming().take(2) {
                let mut stream = conn.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut pending = None;
                let mut buf = String::new();
                while reader.read_line(&mut buf).unwrap() > 0 {
                    let v: serde_json::Value = serde_json::from_str(buf.trim()).unwrap();
                    buf.clear();
                    let reply = match v["op"].as_str() {
                        Some("lookup") => {
                            let c: layr_cache::ActionExecCtx = serde_json::from_value(v["ctx"].clone()).unwrap();
                            let a: Vec<String> = serde_json::from_value(v["args"].clone()).unwrap();
                            match ActionCache::lookup_in_ctx(&repo2.pool, &repo2.db, &a, &c, None).unwrap() {
                                layr_cache::ActionLookupOutcome::Hit { .. } => serde_json::json!({"status":"hit"}),
                                layr_cache::ActionLookupOutcome::Miss(p) => {
                                    pending = Some(p.clone());
                                    serde_json::json!({"status":"miss","prepared":p})
                                }
                                layr_cache::ActionLookupOutcome::Passthrough { reason } => {
                                    serde_json::json!({"status":"passthrough","reason":reason})
                                }
                            }
                        }
                        Some("store_v2") => serde_json::json!({"status":"error","message":"unknown variant `store_v2`"}),
                        Some("store") => {
                            let p: layr_cache::PreparedCompileMiss = serde_json::from_value(v["prepared"].clone()).unwrap();
                            assert!(pending.is_some());
                            ActionCache::store_prepared(&repo2.pool, &repo2.db, &p).unwrap();
                            serde_json::json!({"status":"stored"})
                        }
                        other => panic!("unexpected op {other:?}"),
                    };
                    writeln!(stream, "{reply}").unwrap();
                }
            }
        });
        let _ = fs::remove_file(&out);
        assert_eq!(try_exec_via_cc_daemon(&home2, "demo", &args), Some(0));
        let obj = fs::read(&out).unwrap();
        let _ = fs::remove_file(&out);
        assert_eq!(try_exec_via_cc_daemon(&home2, "demo", &args), Some(0));
        assert_eq!(fs::read(&out).unwrap(), obj);
        srv.join().unwrap();

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&home2);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn cc_daemon_pending_slot_cap_eof_reclaim_and_idle_timeout() {
        let Some(real_cc) = ["clang", "cc", "gcc"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
        else {
            return;
        };
        let home = std::env::temp_dir().join(format!("layr-cc-cap-home-{}", uuid::Uuid::now_v7().simple()));
        let work = std::env::temp_dir().join(format!("layr-cc-cap-work-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let _repo = Repo::init(&home, "demo").unwrap();
        let (s1, s2, o1, o2) = (work.join("a.c"), work.join("b.c"), work.join("a.o"), work.join("b.o"));
        fs::write(&s1, b"int a(void) { return 1; }\n").unwrap();
        fs::write(&s2, b"int b(void) { return 2; }\n").unwrap();
        let a1 =
            vec![real_cc.to_string(), "-c".into(), s1.to_string_lossy().to_string(), "-o".into(), o1.to_string_lossy().into()];
        let a2 =
            vec![real_cc.to_string(), "-c".into(), s2.to_string_lossy().to_string(), "-o".into(), o2.to_string_lossy().into()];
        let ctx = layr_cache::ActionExecCtx { cwd: work.clone(), ..layr_cache::ActionExecCtx::from_current_process() };

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (sock_path, shutdown_tx) =
            rt.block_on(async { spawn_cc_uds_server_with(home.clone(), 1, Duration::from_millis(50)) }).unwrap();

        // Idle connection before any lookup times out.
        let idle = StdUnixStream::connect(&sock_path).unwrap();
        let mut idle_rd = BufReader::new(idle);
        std::thread::sleep(Duration::from_millis(120));
        let mut eof_buf = String::new();
        assert_eq!(idle_rd.read_line(&mut eof_buf).unwrap(), 0, "idle connection must time out");

        let lookup_defer = |args: &[String]| {
            let mut st = StdUnixStream::connect(&sock_path).unwrap();
            let mut rd = BufReader::new(st.try_clone().unwrap());
            let req = serde_json::json!({"op":"lookup","project":"demo","args":args,"ctx":ctx,"local_only":false,"defer_prepared":true});
            writeln!(st, "{req}").unwrap();
            let mut ln = String::new();
            rd.read_line(&mut ln).unwrap();
            (st, rd, serde_json::from_str::<serde_json::Value>(&ln).unwrap())
        };

        // Hold the sole pending slot longer than idle_timeout without replying.
        let (mut st1, mut rd1, r1) = lookup_defer(&a1);
        assert_eq!(r1["status"], "miss");
        assert!(r1.get("prepared").is_none(), "slot 1 should hold pending state on server");
        std::thread::sleep(Duration::from_millis(120));

        // While slot 1 is held, a 2nd client must not block or leak; it gets prepared fallback inline.
        let (_st2, _rd2, r2) = lookup_defer(&a2);
        assert_eq!(r2["status"], "miss");
        assert!(r2["prepared"].is_object(), "saturated server must return prepared inline");

        // Slot 1 is still alive past idle_timeout: deferred StoreV2 succeeds.
        assert!(std::process::Command::new(&a1[0]).args(&a1[1..]).status().unwrap().success());
        writeln!(st1, r#"{{"op":"store_v2","project":"demo","local_only":false}}"#).unwrap();
        let mut st_ln = String::new();
        rd1.read_line(&mut st_ln).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&st_ln).unwrap()["status"], "stored");

        // Idle timeout resumes after Store completes.
        std::thread::sleep(Duration::from_millis(120));
        eof_buf.clear();
        assert_eq!(rd1.read_line(&mut eof_buf).unwrap(), 0, "idle post-store connection must time out");

        // Dead client EOF immediately frees its pending slot.
        let (st3, rd3, r3) = lookup_defer(&a2);
        assert_eq!(r3["status"], "miss");
        assert!(r3.get("prepared").is_none(), "reclaimed slot must be held server-side");
        drop(rd3);
        drop(st3);
        let mut reclaimed = false;
        for _ in 0..50 {
            let (_st4, _rd4, r4) = lookup_defer(&a2);
            if r4.get("prepared").is_none() {
                reclaimed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(reclaimed, "closed client must free pending slot immediately");

        let _ = shutdown_tx.send(());
        drop(rt);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn cc_daemon_slow_compile_exceeding_idle_timeout_stores_deferred_and_inline() {
        use std::os::unix::fs::PermissionsExt;
        let Some(real_cc) = ["clang", "cc", "gcc"]
            .into_iter()
            .find(|c| std::process::Command::new(c).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
        else {
            return;
        };
        for slot_cap in [256usize, 0usize] {
            let home = std::env::temp_dir().join(format!("layr-cc-slow-{slot_cap}-{}", uuid::Uuid::now_v7().simple()));
            let work = std::env::temp_dir().join(format!("layr-cc-slow-work-{slot_cap}-{}", uuid::Uuid::now_v7().simple()));
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&work).unwrap();
            let repo = Repo::init(&home, "demo").unwrap();
            let (src, out, slow_cc) = (work.join("slow.c"), work.join("slow.o"), work.join("clang-slow"));
            fs::write(&src, b"int slow(void) { return 42; }\n").unwrap();
            fs::write(&slow_cc, format!("#!/bin/sh\nsleep 0.15\nexec '{real_cc}' \"$@\"\n")).unwrap();
            fs::set_permissions(&slow_cc, fs::Permissions::from_mode(0o755)).unwrap();
            let args = vec![
                slow_cc.to_string_lossy().to_string(),
                "-c".into(),
                src.to_string_lossy().to_string(),
                "-o".into(),
                out.to_string_lossy().to_string(),
            ];

            let rt = tokio::runtime::Runtime::new().unwrap();
            let (sock_path, shutdown_tx) =
                rt.block_on(async { spawn_cc_uds_server_with(home.clone(), slot_cap, Duration::from_millis(50)) }).unwrap();

            assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), Some(0));
            let obj = fs::read(&out).unwrap();
            assert_eq!(ActionCache::stats(&repo.db).unwrap().stored_entries, 1, "slot_cap={slot_cap} must store");
            fs::remove_file(&out).unwrap();
            assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), Some(0));
            assert_eq!(fs::read(&out).unwrap(), obj);
            assert_eq!(ActionCache::stats(&repo.db).unwrap().hits, 1, "slot_cap={slot_cap} second run must hit");

            // Legacy inline client (no defer_prepared) sleeping past idle_timeout before Store also succeeds.
            let src2 = work.join("legacy.c");
            let out2 = work.join("legacy.o");
            fs::write(&src2, b"int leg(void) { return 7; }\n").unwrap();
            let args2 = vec![
                real_cc.to_string(),
                "-c".into(),
                src2.to_string_lossy().to_string(),
                "-o".into(),
                out2.to_string_lossy().to_string(),
            ];
            let mut s = StdUnixStream::connect(&sock_path).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let ctx = layr_cache::ActionExecCtx { cwd: work.clone(), ..layr_cache::ActionExecCtx::from_current_process() };
            let req = serde_json::json!({"op":"lookup","project":"demo","args":args2,"ctx":ctx,"local_only":false});
            writeln!(s, "{req}").unwrap();
            let mut ln = String::new();
            r.read_line(&mut ln).unwrap();
            let miss: serde_json::Value = serde_json::from_str(&ln).unwrap();
            assert_eq!(miss["status"], "miss");
            assert!(miss["prepared"].is_object());
            std::thread::sleep(Duration::from_millis(150));
            assert!(std::process::Command::new(&args2[0]).args(&args2[1..]).status().unwrap().success());
            let store = serde_json::json!({"op":"store","project":"demo","prepared":miss["prepared"],"local_only":false});
            writeln!(s, "{store}").unwrap();
            ln.clear();
            r.read_line(&mut ln).unwrap();
            assert_eq!(serde_json::from_str::<serde_json::Value>(&ln).unwrap()["status"], "stored");
            assert_eq!(ActionCache::stats(&repo.db).unwrap().stored_entries, 2);

            let _ = shutdown_tx.send(());
            drop(rt);
            let _ = fs::remove_dir_all(&home);
            let _ = fs::remove_dir_all(&work);
        }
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
