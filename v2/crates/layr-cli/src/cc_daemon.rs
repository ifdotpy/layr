//! Local compiler cache socket for `layr-cc` and `layr-rustc`.
//!
//! When a local `layr host` or `layr peer serve` daemon is running, `layr-cc` connects over a
//! local Unix Domain Socket using only `std::os::unix::net::UnixStream` — avoiding per-invocation
//! SQLite open, Tokio runtime creation, and TLS/HTTP2 client initialization in the compiler wrapper.
//!
//! Inside the daemon:
//! - `Repo` (`ObjectPool` + `ProjectDb`) and `PeerActionCache` (persistent HTTP/2 connection pool)
//!   stay warm in memory across all concurrent compiler invocations.
//! - Cache misses still execute the real compiler in the `layr-cc` client process itself (preserving
//!   process groups, stdio, signals, and working directory), then call `Store` on `exit == 0`.
//! - Local `.o` + Direct Mode manifest persistence completes synchronously; remote peer write-through
//!   (`PUT /v2/projects/{project}/action/{key}`) runs asynchronously on the daemon's worker pool so
//!   the compiler exits immediately without waiting for LAN RTT.
//! - Any degraded-mode peer diagnostic emitted inside the daemon is forwarded back to `layr-cc` so
//!   it always surfaces on the caller's stderr.

use std::path::{Path, PathBuf};

/// The daemon writes cache hits before replying. Select the same Layr release
/// before connecting, even when shortening the path for macOS's 104-byte limit.
pub fn cc_socket_path(home: &Path) -> PathBuf {
    let direct = home.join(concat!("cc-", env!("CARGO_PKG_VERSION"), ".sock"));
    if direct.as_os_str().len() <= 96 {
        return direct;
    }
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(direct.as_os_str().as_encoded_bytes());
    let tag = hex::encode(&h.finalize()[..8]);
    std::env::temp_dir().join(format!("layr-cc-{tag}.sock"))
}

#[cfg(unix)]
mod imp {
    use super::cc_socket_path;
    use anyhow::{Context, Result};
    use layr_cache::{
        ActionCache, ActionCacheRemote, ActionExecCtx, ActionLookupOutcome, PreparedCompileMiss,
        PreparedRustcMiss, RustcActionCache, RustcExecCtx, RustcLookupOutcome,
    };
    use layr_core::Repo;
    use layr_net::PeerActionCache;
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
    use tokio::net::UnixListener;
    use tokio::sync::oneshot;

    /// Refresh cached `Repo` + `PeerActionCache` every 30s so newly added/removed remotes take
    /// effect automatically without restarting the daemon.
    const PROJECT_CACHE_TTL: Duration = Duration::from_secs(30);
    const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(120);

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum CcReq {
        Lookup {
            project: String,
            args: Vec<String>,
            ctx: ActionExecCtx,
            local_only: bool,
        },
        Store {
            project: String,
            prepared: PreparedCompileMiss,
            local_only: bool,
        },
        RustcLookup {
            project: String,
            args: Vec<String>,
            ctx: RustcExecCtx,
            local_only: bool,
        },
        RustcStore {
            project: String,
            prepared: PreparedRustcMiss,
            local_only: bool,
        },
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    enum CcResp {
        Hit {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            degraded: Option<String>,
        },
        Miss {
            prepared: PreparedCompileMiss,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            degraded: Option<String>,
        },
        RustcMiss {
            prepared: PreparedRustcMiss,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            degraded: Option<String>,
        },
        Passthrough {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            degraded: Option<String>,
            /// Why `layr-cc` did not cache the command. Absent for `layr-rustc`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            reason: Option<String>,
        },
        Stored {
            #[serde(default, skip_serializing_if = "Option::is_none")]
            degraded: Option<String>,
        },
        Error {
            message: String,
        },
    }

    struct CachedProject {
        repo: Repo,
        remote: Option<Arc<PeerActionCache>>,
        loaded_at: Instant,
    }

    struct CcDaemonState {
        home: PathBuf,
        projects: Mutex<HashMap<String, Arc<CachedProject>>>,
    }

    impl CcDaemonState {
        fn new(home: PathBuf) -> Self {
            Self {
                home,
                projects: Mutex::new(HashMap::new()),
            }
        }

        fn get_or_open(&self, project: &str) -> Result<Arc<CachedProject>> {
            {
                let guard = self.projects.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.get(project) {
                    if entry.loaded_at.elapsed() < PROJECT_CACHE_TTL {
                        return Ok(entry.clone());
                    }
                }
            }
            let repo = Repo::open(&self.home, project)?;
            let remote = PeerActionCache::from_repo_ignoring_env(&repo)
                .ok()
                .flatten()
                .map(Arc::new);
            let entry = Arc::new(CachedProject {
                repo,
                remote,
                loaded_at: Instant::now(),
            });
            let mut guard = self.projects.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(project.to_string(), entry.clone());
            Ok(entry)
        }
    }

    fn handle_request(state: &Arc<CcDaemonState>, req: CcReq) -> CcResp {
        let project = match &req {
            CcReq::Lookup { project, .. }
            | CcReq::Store { project, .. }
            | CcReq::RustcLookup { project, .. }
            | CcReq::RustcStore { project, .. } => project.as_str(),
        };
        let entry = match state.get_or_open(project) {
            Ok(e) => e,
            Err(e) => return CcResp::Error { message: e.to_string() },
        };
        let remote_for = |local_only: bool| {
            (!local_only).then(|| entry.remote.as_deref()).flatten()
        };
        let take_degraded = |local_only: bool| {
            remote_for(local_only).and_then(|r| r.take_degraded_notice())
        };
        match req {
            CcReq::Lookup { args, ctx, local_only, .. } => {
                let remote_ref = remote_for(local_only).map(|r| r as &dyn ActionCacheRemote);
                let outcome = ActionCache::lookup_in_ctx(&entry.repo.pool, &entry.repo.db, &args, &ctx, remote_ref);
                let degraded = take_degraded(local_only);
                match outcome {
                    Ok(ActionLookupOutcome::Hit { .. }) => CcResp::Hit { degraded },
                    Ok(ActionLookupOutcome::Miss(prepared)) => CcResp::Miss { prepared, degraded },
                    Ok(ActionLookupOutcome::Passthrough { reason }) => {
                        CcResp::Passthrough { degraded, reason: Some(reason) }
                    }
                    Err(e) => CcResp::Error { message: e.to_string() },
                }
            }
            CcReq::Store { prepared, local_only, .. } => {
                match ActionCache::store_prepared(&entry.repo.pool, &entry.repo.db, &prepared) {
                    Ok(Some((key, oid, payload))) => {
                        let degraded = take_degraded(local_only);
                        if !local_only {
                            if let Some(rem) = entry.remote.clone() {
                                let entry_bg = entry.clone();
                                tokio::task::spawn_blocking(move || {
                                    if !rem.put_action(&key, &oid, &payload) {
                                        ActionCache::record_remote_error(&entry_bg.repo.db);
                                    }
                                });
                            }
                        }
                        CcResp::Stored { degraded }
                    }
                    Ok(None) => CcResp::Stored { degraded: None },
                    Err(e) => CcResp::Error { message: e.to_string() },
                }
            }
            CcReq::RustcLookup { args, ctx, local_only, .. } => {
                let remote_ref = remote_for(local_only).map(|r| r as &dyn ActionCacheRemote);
                let outcome = RustcActionCache::lookup_in_ctx(&entry.repo.pool, &entry.repo.db, &args, &ctx, remote_ref);
                let degraded = take_degraded(local_only);
                match outcome {
                    Ok(RustcLookupOutcome::Hit { .. }) => CcResp::Hit { degraded },
                    Ok(RustcLookupOutcome::Miss(prepared)) => CcResp::RustcMiss { prepared, degraded },
                    Ok(RustcLookupOutcome::Passthrough) => CcResp::Passthrough { degraded, reason: None },
                    Err(e) => CcResp::Error { message: e.to_string() },
                }
            }
            CcReq::RustcStore { prepared, local_only, .. } => {
                match RustcActionCache::store_prepared_with_manifest(&entry.repo.pool, &entry.repo.db, &prepared) {
                    Ok(Some(stored)) => {
                        let degraded = take_degraded(local_only);
                        if !local_only {
                            if let Some(rem) = entry.remote.clone() {
                                let entry_bg = entry.clone();
                                tokio::task::spawn_blocking(move || {
                                    let ok = rem.put_action(&stored.action_key, &stored.action_oid, &stored.action_payload)
                                        && rem.put_action(&stored.direct_key, &stored.manifest_oid, &stored.manifest_payload);
                                    if !ok {
                                        RustcActionCache::record_remote_error(&entry_bg.repo.db);
                                    }
                                });
                            }
                        }
                        CcResp::Stored { degraded }
                    }
                    Ok(None) => CcResp::Stored { degraded: None },
                    Err(e) => CcResp::Error { message: e.to_string() },
                }
            }
        }
    }

    /// Start the local compiler cache server on the current Tokio runtime.
    /// Returns `(socket_path, shutdown_tx)`.
    pub fn spawn_cc_uds_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
        let sock_path = cc_socket_path(&home);
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Remove any stale socket file from a previous crashed daemon.
        if sock_path.exists() {
            let _ = fs::remove_file(&sock_path);
        }
        let listener = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind layr-cc UDS {}", sock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        }

        let state = Arc::new(CcDaemonState::new(home));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let cleanup_path = sock_path.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        let Ok((stream, _)) = accept_res else {
                            continue;
                        };
                        let st = state.clone();
                        tokio::spawn(async move {
                            let (read_half, mut write_half) = stream.into_split();
                            let mut reader = TokioBufReader::new(read_half);
                            let mut line = String::new();
                            while let Ok(n) = reader.read_line(&mut line).await {
                                if n == 0 {
                                    break;
                                }
                                let trimmed = line.trim();
                                let resp = if trimmed.is_empty() {
                                    line.clear();
                                    continue;
                                } else {
                                    match serde_json::from_str::<CcReq>(trimmed) {
                                        Ok(req) => {
                                            let st_blk = st.clone();
                                            match tokio::task::spawn_blocking(move || {
                                                handle_request(&st_blk, req)
                                            })
                                            .await
                                            {
                                                Ok(r) => r,
                                                Err(e) => CcResp::Error {
                                                    message: format!("daemon worker panic: {e}"),
                                                },
                                            }
                                        }
                                        Err(e) => CcResp::Error {
                                            message: format!("invalid request json: {e}"),
                                        },
                                    }
                                };
                                line.clear();
                                if let Ok(mut out) = serde_json::to_vec(&resp) {
                                    out.push(b'\n');
                                    if write_half.write_all(&out).await.is_err() {
                                        break;
                                    }
                                    let _ = write_half.flush().await;
                                }
                            }
                        });
                    }
                }
            }
            let _ = fs::remove_file(&cleanup_path);
        });

        Ok((sock_path, shutdown_tx))
    }

    fn send_req(
        writer: &mut UnixStream,
        reader: &mut BufReader<UnixStream>,
        req: &CcReq,
    ) -> Option<CcResp> {
        let mut payload = serde_json::to_vec(req).ok()?;
        payload.push(b'\n');
        writer.write_all(&payload).ok()?;
        writer.flush().ok()?;
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        serde_json::from_str::<CcResp>(line.trim()).ok()
    }

    fn run_real_compiler(args: &[String]) -> i32 {
        if args.is_empty() {
            return 1;
        }
        Command::new(&args[0])
            .args(&args[1..])
            .status()
            .map(|s| s.code().unwrap_or(1))
            .unwrap_or(1)
    }

    /// Connect to the local compiler socket only after verifying the socket is owned by the current
    /// effective UID (and on Linux/macOS verifying the connected peer UID matches), so a foreign
    /// user squatting a predictable `/tmp/layr-cc-*.sock` fallback path can never capture client
    /// environment variables.
    fn connect_verified_cc_socket(sock: &Path) -> Option<UnixStream> {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let my_uid = unsafe { libc::geteuid() };
        let meta = fs::symlink_metadata(sock).ok()?;
        if meta.uid() != my_uid {
            return None;
        }
        let stream = UnixStream::connect(sock).ok()?;
        if !peer_uid_matches(&stream, my_uid) {
            return None;
        }
        Some(stream)
    }

    #[cfg(target_os = "linux")]
    fn peer_uid_matches(stream: &UnixStream, expected_uid: libc::uid_t) -> bool {
        use std::os::unix::io::AsRawFd;
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `stream` is a live Unix domain socket fd and `cred` is properly sized.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == expected_uid
    }

    #[cfg(target_os = "macos")]
    fn peer_uid_matches(stream: &UnixStream, expected_uid: libc::uid_t) -> bool {
        use std::os::unix::io::AsRawFd;
        let mut euid: libc::uid_t = u32::MAX;
        let mut egid: libc::gid_t = u32::MAX;
        // SAFETY: `stream` is a live Unix domain socket fd.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
        rc == 0 && euid == expected_uid
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn peer_uid_matches(_stream: &UnixStream, _expected_uid: libc::uid_t) -> bool {
        true
    }

    fn env_flag(name: &str) -> bool {
        std::env::var(name)
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    }

    fn try_exec_daemon_inner(home: &Path, project: &str, args: &[String], is_rustc: bool) -> Option<i32> {
        if args.is_empty() || env_flag("LAYR_CC_NO_DAEMON") {
            return None;
        }
        let sock = cc_socket_path(home);
        let mut stream = connect_verified_cc_socket(&sock)?;
        let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));
        let mut reader = BufReader::new(stream.try_clone().ok()?);

        let local_only = env_flag("LAYR_CC_LOCAL_ONLY");
        let lookup = if is_rustc {
            CcReq::RustcLookup {
                project: project.to_string(),
                args: args.to_vec(),
                ctx: RustcExecCtx::from_current_process(),
                local_only,
            }
        } else {
            CcReq::Lookup {
                project: project.to_string(),
                args: args.to_vec(),
                ctx: ActionExecCtx::from_current_process(),
                local_only,
            }
        };
        let resp = send_req(&mut stream, &mut reader, &lookup)?;
        let emit_deg = |deg: Option<String>| {
            if let Some(msg) = deg {
                eprintln!("{msg}");
            }
        };

        let store_req = match resp {
            CcResp::Hit { degraded } => {
                emit_deg(degraded);
                return Some(0);
            }
            CcResp::Passthrough { degraded, reason } => {
                emit_deg(degraded);
                if let Some(reason) = reason {
                    layr_cache::explain_passthrough(&reason);
                }
                return Some(run_real_compiler(args));
            }
            CcResp::Miss { prepared, degraded } if !is_rustc => {
                emit_deg(degraded);
                CcReq::Store { project: project.to_string(), prepared, local_only }
            }
            CcResp::RustcMiss { prepared, degraded } if is_rustc => {
                emit_deg(degraded);
                CcReq::RustcStore { project: project.to_string(), prepared, local_only }
            }
            _ => return None,
        };
        let exit_code = run_real_compiler(args);
        if exit_code == 0 {
            if let Some(CcResp::Stored { degraded }) = send_req(&mut stream, &mut reader, &store_req) {
                emit_deg(degraded);
            }
        }
        Some(exit_code)
    }

    /// Zero-Tokio, zero-SQLite client fast path for `layr-cc`.
    pub fn try_exec_via_cc_daemon(home: &Path, project: &str, args: &[String]) -> Option<i32> {
        try_exec_daemon_inner(home, project, args, false)
    }

    /// Zero-Tokio, zero-SQLite client fast path for `layr-rustc` (`RUSTC_WRAPPER=layr-rustc`).
    pub fn try_exec_rustc_via_cc_daemon(home: &Path, project: &str, args: &[String]) -> Option<i32> {
        try_exec_daemon_inner(home, project, args, true)
    }
}

#[cfg(not(unix))]
mod imp {
    use anyhow::Result;
    use std::path::{Path, PathBuf};
    use tokio::sync::oneshot;

    pub fn spawn_cc_uds_server(home: PathBuf) -> Result<(PathBuf, oneshot::Sender<()>)> {
        let (tx, _rx) = oneshot::channel();
        Ok((super::cc_socket_path(&home), tx))
    }

    pub fn try_exec_via_cc_daemon(_home: &Path, _project: &str, _args: &[String]) -> Option<i32> {
        None
    }

    pub fn try_exec_rustc_via_cc_daemon(
        _home: &Path,
        _project: &str,
        _args: &[String],
    ) -> Option<i32> {
        None
    }
}

pub use imp::{spawn_cc_uds_server, try_exec_rustc_via_cc_daemon, try_exec_via_cc_daemon};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use layr_cache::ActionCache;
    use layr_core::Repo;
    use std::fs;
    use std::process::Command;

    #[test]
    fn cc_socket_includes_the_layr_release() {
        let home = Path::new("home");
        let name = format!("cc-{}.sock", env!("CARGO_PKG_VERSION"));
        assert_eq!(cc_socket_path(home), home.join(name));
    }

    #[test]
    fn cc_socket_shortens_the_versioned_path_for_long_homes() {
        use sha2::{Digest, Sha256};

        let home = PathBuf::from("a".repeat(100));
        let full = home.join(format!("cc-{}.sock", env!("CARGO_PKG_VERSION")));
        let digest = Sha256::digest(full.as_os_str().as_encoded_bytes());
        let tag = hex::encode(&digest[..8]);
        let expected = std::env::temp_dir().join(format!("layr-cc-{tag}.sock"));
        assert_eq!(cc_socket_path(&home), expected);
    }

    #[test]
    fn cc_daemon_uds_roundtrip_miss_store_and_direct_hit() {
        let Some(real_cc) = ["clang", "cc", "gcc"].into_iter().find(|c| {
            Command::new(c)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        }) else {
            return;
        };

        let home = std::env::temp_dir().join(format!(
            "layr-cc-uds-home-{}",
            uuid::Uuid::now_v7().simple()
        ));
        let work = std::env::temp_dir().join(format!(
            "layr-cc-uds-work-{}",
            uuid::Uuid::now_v7().simple()
        ));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        let repo = Repo::init(&home, "demo").unwrap();

        let src = work.join("u.c");
        let out = work.join("u.o");
        let dep = work.join("u.d");
        fs::write(&src, b"int square(int x) { return x * x; }\n").unwrap();

        let args = vec![
            real_cc.to_string(),
            "-MD".into(),
            "-MF".into(),
            dep.to_string_lossy().to_string(),
            "-c".into(),
            src.to_string_lossy().to_string(),
            "-o".into(),
            out.to_string_lossy().to_string(),
        ];

        // No daemon running -> returns None cleanly so caller falls back.
        assert_eq!(try_exec_via_cc_daemon(&home, "demo", &args), None);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (sock_path, shutdown_tx) = rt
            .block_on(async { spawn_cc_uds_server(home.clone()) })
            .unwrap();
        assert!(sock_path.exists());

        // 1st compile via UDS -> Miss + local compile + Store
        let c1 = try_exec_via_cc_daemon(&home, "demo", &args);
        assert_eq!(c1, Some(0));
        assert!(out.is_file());
        let obj1 = fs::read(&out).unwrap();

        // Remove outputs -> 2nd compile via UDS -> Direct Mode Hit!
        let _ = fs::remove_file(&out);
        let _ = fs::remove_file(&dep);
        let c2 = try_exec_via_cc_daemon(&home, "demo", &args);
        assert_eq!(c2, Some(0));
        assert_eq!(fs::read(&out).unwrap(), obj1);
        assert!(dep.is_file());

        // An unsupported flag runs the compiler, and the daemon records why.
        let mut unsupported = args.clone();
        unsupported.insert(1, "-fno-new-unknown-flag-for-test".into());
        assert!(try_exec_via_cc_daemon(&home, "demo", &unsupported).is_some());

        let stats = ActionCache::stats(&repo.db).unwrap();
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.direct_hits, 1);
        assert_eq!(stats.passthroughs, 1);
        assert_eq!(stats.passthrough_reasons.get("unsupported flag -fno-new-unknown-flag-for-test"), Some(&1));

        let _ = shutdown_tx.send(());
        drop(rt);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn cc_daemon_uds_rustc_roundtrip_miss_store_and_hit() {
        if !Command::new("rustc")
            .arg("-vV")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let home = std::env::temp_dir().join(format!(
            "layr-rustc-uds-home-{}",
            uuid::Uuid::now_v7().simple()
        ));
        let work = std::env::temp_dir().join(format!(
            "layr-rustc-uds-work-{}",
            uuid::Uuid::now_v7().simple()
        ));
        let out_dir = work.join("out");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        let repo = Repo::init(&home, "demo").unwrap();

        let src = work.join("lib.rs");
        fs::write(&src, b"pub fn triple(x: i32) -> i32 { x * 3 }\n").unwrap();
        let args = vec![
            "rustc".to_string(),
            "--crate-name".into(),
            "demo_tri".into(),
            "--crate-type".into(),
            "rlib".into(),
            "--emit=dep-info,metadata,link".into(),
            "--out-dir".into(),
            out_dir.to_string_lossy().to_string(),
            src.to_string_lossy().to_string(),
        ];

        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_sock, shutdown_tx) = rt
            .block_on(async { spawn_cc_uds_server(home.clone()) })
            .unwrap();

        // 1st compile via UDS -> Miss + local rustc + Store
        assert_eq!(try_exec_rustc_via_cc_daemon(&home, "demo", &args), Some(0));
        let rlib = out_dir.join("libdemo_tri.rlib");
        assert!(rlib.is_file());
        let bytes1 = fs::read(&rlib).unwrap();

        // Remove outputs -> 2nd compile via UDS -> instant Hit!
        let _ = fs::remove_dir_all(&out_dir);
        fs::create_dir_all(&out_dir).unwrap();
        assert_eq!(try_exec_rustc_via_cc_daemon(&home, "demo", &args), Some(0));
        assert_eq!(fs::read(&rlib).unwrap(), bytes1);

        let st = layr_cache::RustcActionCache::stats(&repo.db).unwrap();
        assert_eq!(st.misses, 1);
        assert_eq!(st.hits, 1);

        let _ = shutdown_tx.send(());
        drop(rt);
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&work);
    }
}
