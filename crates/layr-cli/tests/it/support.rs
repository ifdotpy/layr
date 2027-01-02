use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::de::DeserializeOwned;

pub use layr_testkit::{Backend, Sandbox, Template};

pub fn layr_bin() -> PathBuf {
    layr_testkit::layr_bin!()
}

#[allow(dead_code)]
pub fn sandbox(label: &str) -> Sandbox {
    Sandbox::new(label).expect("create isolated test sandbox")
}

pub fn sandbox_for(label: &str, backend: Backend) -> Sandbox {
    Sandbox::new_for_backend(label, backend).expect("create backend test sandbox")
}

/// Wait until no detached `layr sys sweep --trash-only` worker of `home` runs. `layr close`
/// starts one and returns at once; it writes under `home/locks`, so a test that removes `home`
/// right after a close races with it. `spawn` returns after the exec, so a worker that close
/// started is already visible here.
pub fn wait_for_trash_reapers(home: &Path) {
    let pattern = format!("--home {} sys sweep --trash-only", home.display());
    let idle = layr_testkit::wait_until(std::time::Duration::from_secs(60), std::time::Duration::from_millis(20), || {
        let out = Command::new("pgrep").arg("-f").arg("--").arg(&pattern).output().expect("run pgrep");
        assert!(matches!(out.status.code(), Some(0 | 1)), "pgrep failed: {out:?}");
        out.status.code() == Some(1)
    });
    assert!(idle, "a trash reaper of {} still runs after 60s", home.display());
}

/// Legacy-compatible temporary directory under `$TMPDIR` with safety checks.
pub fn tmp_dir(name: &str) -> PathBuf {
    layr_testkit::sandbox::assert_safe_test_environment().expect("unsafe layr test environment");
    let p = std::env::temp_dir().join(format!("layr2-it-{}-{}-{}", name, std::process::id(), uuid::Uuid::now_v7().simple()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Legacy-compatible `layr` invocation helper with hostile env scrubbing.
pub fn run_layr(home: &Path, cwd: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new(layr_bin());
    layr_testkit::sandbox::scrub_hostile_env(&mut cmd);
    cmd.arg("--home").arg(home);
    cmd.env("LAYR_HOME", home);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("spawn layr")
}

pub fn assert_ok(out: &Output, label: &str) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{label} failed (exit={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}", out.status.code());
    stdout
}

/// Run `layr` and assert exit 0, returning stdout (auto-labeled with argv, cwd, and caller location).
#[track_caller]
#[allow(dead_code)]
pub fn layr_ok(home: &Path, cwd: Option<&Path>, args: &[&str]) -> String {
    let loc = std::panic::Location::caller();
    let out = run_layr(home, cwd, args);
    let label = format!("layr {} (cwd={:?} at {}:{})", args.join(" "), cwd, loc.file(), loc.line());
    assert_ok(&out, &label)
}

/// Run `layr`, assert exit 0, and deserialize JSON stdout into `T`.
#[track_caller]
#[allow(dead_code)]
pub fn layr_json<T: DeserializeOwned>(home: &Path, cwd: Option<&Path>, args: &[&str]) -> T {
    let loc = std::panic::Location::caller();
    let stdout = layr_ok(home, cwd, args);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "parse JSON from `layr {}` (cwd={:?} at {}:{}): {e}\nstdout:\n{stdout}",
            args.join(" "),
            cwd,
            loc.file(),
            loc.line()
        )
    })
}

/// Run `layr` and assert non-zero exit, returning the raw `Output`.
#[track_caller]
#[allow(dead_code)]
pub fn layr_err(home: &Path, cwd: Option<&Path>, args: &[&str]) -> Output {
    let loc = std::panic::Location::caller();
    let out = run_layr(home, cwd, args);
    assert!(
        !out.status.success(),
        "layr {} unexpectedly succeeded (cwd={:?} at {}:{})\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        cwd,
        loc.file(),
        loc.line(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

/// Isolated `Sandbox` paired with an initialized `layr` project and convenient line helpers.
#[allow(dead_code)]
pub struct RepoFixture {
    pub sb: Sandbox,
    pub project: String,
    pub main: PathBuf,
}

#[allow(dead_code)]
impl RepoFixture {
    pub fn init(label: &str, project: &str) -> Self {
        let sb = sandbox(label);
        sb.layr(layr_bin(), None, ["init", project]).ok().unwrap();
        let main = sb.home().join("projects").join(project).join("lines/main");
        Self { sb, project: project.to_string(), main }
    }

    pub fn line(&self, name: &str) -> PathBuf {
        self.sb.home().join("projects").join(&self.project).join("lines").join(name)
    }

    pub fn layr<I, S>(&self, cwd: &Path, args: I) -> layr_testkit::Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.sb.layr(layr_bin(), Some(cwd), args)
    }
}

/// Initialize a `"demo"` project inside `sb` with 2 commits (`@^` and `@`) and return `lines/main`.
#[allow(dead_code)]
pub fn init_cost_repo(sb: &Sandbox) -> PathBuf {
    sb.layr(layr_bin(), None, ["new", "demo"]).ok().unwrap();
    let main = sb.home().join("projects/demo/lines/main");
    std::fs::write(main.join("a.txt"), "v1\nline2\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "c1"]).ok().unwrap();
    std::fs::write(main.join("a.txt"), "v2\nline2\n").unwrap();
    std::fs::write(main.join("b.txt"), "hello\n").unwrap();
    sb.layr(layr_bin(), Some(&main), ["snap", "-m", "c2"]).ok().unwrap();
    main
}

/// Create a bare Git remote `"origin"` for `main`, register it, and push `main`.
#[allow(dead_code)]
pub fn init_cost_origin(sb: &Sandbox, main: &Path) -> PathBuf {
    let bare = sb.dir().join("origin.git");
    sb.cmd("git", None, ["init", "--bare", &bare.to_string_lossy()]).ok().unwrap();
    let url = format!("file://{}", bare.display());
    sb.layr(layr_bin(), Some(main), ["trust", "remote", "add", "origin", &url]).ok().unwrap();
    sb.layr(layr_bin(), Some(main), ["push", "origin"]).ok().unwrap();
    bare
}

/// Seed a trusted peer record in `sb`'s home + `"demo"` project so `trust revoke` mutates real rows.
#[allow(dead_code)]
pub fn seed_cost_peer(sb: &Sandbox, peer_id: &str) {
    for db_path in [sb.home().join("peers.sqlite"), sb.home().join("projects/demo/meta.sqlite")] {
        let db = layr_core::ProjectDb::open(&db_path).unwrap();
        db.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                 VALUES (?1, 'cost-peer', '00', '00', '[\"read\",\"write\"]', 1)",
                [peer_id],
            )?;
            Ok(())
        })
        .unwrap();
    }
}

/// A `layr host` started for a test. On drop it stops the host and lazily
/// unmounts any LayrFS mount still left under its home, so a failed or
/// killed test never leaves an `ENOTCONN` mount behind.
pub struct Host(Option<std::process::Child>, PathBuf);

impl Host {
    pub fn start(mut cmd: Command, home: &Path) -> anyhow::Result<Self> {
        let mut child = cmd
            .args(["host", "start", "--listen", "127.0.0.1:0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !home.join("host.json").is_file() {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("layr host exited early: {status}");
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("timed out waiting for host.json");
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        Ok(Self(Some(child), home.to_path_buf()))
    }

    /// A host for `sb` when `backend` needs one.
    #[allow(dead_code)]
    pub fn for_backend(sb: &Sandbox, backend: Backend) -> Option<Self> {
        backend.caps().contains(layr_testkit::Caps::NEEDS_DAEMON).then(|| {
            let mut cmd = Command::new(layr_bin());
            cmd.env("LAYR_HOME", sb.home()).env("LAYR_ROOT", sb.layr_root());
            Host::start(cmd, sb.home()).unwrap()
        })
    }

    /// Kill the host like a crash would. Its mounts stay behind until drop.
    pub fn kill_and_disarm(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while child.try_wait().ok().flatten().is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let home = std::fs::canonicalize(&self.1).unwrap_or_else(|_| self.1.clone());
        let rows = layr_objects::mountinfo::read().unwrap_or_default();
        // `fusermount3 -u` takes the topmost mount at a path, which can be a test's own over a line.
        let top: std::collections::BTreeMap<_, _> =
            rows.iter().filter(|r| r.mount_point.starts_with(&home)).map(|r| (&r.mount_point, r)).collect();
        for row in top.values().filter(|r| r.source.starts_with("layr:")) {
            let _ = Command::new("fusermount3").arg("-uz").arg(&row.mount_point).status();
        }
    }
}

/// Loopback `PeerServer` for cost & network-contract tests (auto-shuts down on drop).
#[allow(dead_code)]
pub struct CostPeer {
    pub rt: tokio::runtime::Runtime,
    pub server: Option<layr_net::PeerServer>,
    pub srv_home: PathBuf,
    pub addr: String,
    pub code: String,
}

#[allow(dead_code)]
impl CostPeer {
    pub fn start(sb: &Sandbox) -> Self {
        Self::start_with_run(sb, None)
    }

    pub fn start_with_run(sb: &Sandbox, run_handler: Option<layr_net::RemoteRunHandler>) -> Self {
        let srv_home = sb.dir().join(format!("peer-srv-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&srv_home).unwrap();
        let _ = layr_core::GlobalConfig::load_or_init(&srv_home).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let pair_state = std::sync::Arc::new(layr_net::PeerPairState::generate_with_caps(
            layr_net::DEFAULT_PAIR_TTL_SECS,
            layr_net::caps_for_role("admin").unwrap(),
            vec!["*".into()],
            Some("demo".into()),
        ));
        let code = pair_state.code();
        let server = rt.block_on(layr_net::PeerServer::bind(&srv_home, "127.0.0.1:0", Some(pair_state), run_handler)).unwrap();
        let addr = server.local_addr().to_string();
        Self { rt, server: Some(server), srv_home, addr, code }
    }

    pub fn pair_sandbox(&self, sb: &Sandbox) -> String {
        let out = self
            .rt
            .block_on(layr_net::pair_with_peer_async(sb.home(), Some("demo"), &self.addr, &self.code, vec!["*".into()]))
            .unwrap();
        out.remote_name
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for CostPeer {
    fn drop(&mut self) {
        if let Some(srv) = self.server.take() {
            srv.shutdown();
        }
    }
}

/// Paired repo + loopback peer remote ready for `pull`/`push`/`peer`/`cache fetch-warm`/`run --on`.
#[allow(dead_code)]
pub fn init_cost_peer_repo(sb: &Sandbox) -> (CostPeer, PathBuf, String) {
    let main = init_cost_repo(sb);
    let peer = CostPeer::start(sb);
    let remote = peer.pair_sandbox(sb);
    (peer, main, remote)
}

/// Paired repo + loopback peer remote with a stub `--on <peer>` run handler.
#[allow(dead_code)]
pub fn init_cost_peer_with_run(sb: &Sandbox) -> (CostPeer, PathBuf, String) {
    let main = init_cost_repo(sb);
    let handler: layr_net::RemoteRunHandler = std::sync::Arc::new(|_| {
        Ok(layr_net::RemoteRunResponse {
            exit_code: 0,
            stdout: "ok\n".into(),
            stderr: String::new(),
            duration_ms: 1,
            runner_peer_id: "srv".into(),
            check_attachment: None,
            updated_caches: Vec::new(),
            skipped_caches: Vec::new(),
        })
    });
    let peer = CostPeer::start_with_run(sb, Some(handler));
    let remote = peer.pair_sandbox(sb);
    (peer, main, remote)
}

/// Seed new files (a commit), an annotated tag (1 git object), or an attachment blob (1 blob) on `peer`'s server repo.
#[allow(dead_code)]
pub fn seed_peer_commit(peer: &CostPeer, files: &[(&str, &[u8])], single_tag: bool, attachment: bool) -> String {
    let repo = layr_core::Repo::open(&peer.srv_home, "demo").unwrap();
    let head_oid = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
    let oid = if !files.is_empty() {
        let out = Command::new(layr_bin())
            .env("LAYR_HOME", &peer.srv_home)
            .args(["-p", "demo", "fork", "seed", "--from", "main"])
            .output()
            .unwrap();
        assert!(out.status.success(), "fork seed on peer failed: {}", String::from_utf8_lossy(&out.stderr));
        let line = PathBuf::from(repo.get_line("seed").unwrap().unwrap().path);
        for &(rel, bytes) in files {
            let p = line.join(rel);
            if let Some(par) = p.parent() {
                std::fs::create_dir_all(par).unwrap();
            }
            std::fs::write(p, bytes).unwrap();
        }
        let cs = repo
            .commit("seed", layr_core::CommitOptions { message: "seed".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let o = cs[0].oid.clone();
        repo.set_ref("main", "refs/heads/main", &o, false).unwrap();
        o
    } else {
        head_oid
    };
    if single_tag {
        let body = format!("object {oid}\ntype commit\ntag v1\ntagger T <t@e> 1 +0000\n\nmsg\n");
        let tag = repo.pool.put_git_object(layr_objects::GitObjKind::Tag, body.as_bytes()).unwrap();
        repo.set_ref("main", "refs/tags/v1", &tag.to_hex(), false).unwrap();
    }
    if attachment {
        let blob = repo.pool.put_blob(b"net-contract-attachment-blob").unwrap();
        repo.db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at)
                     VALUES ('att-net-1', 'commit', ?1, 'note', 'srv', 'sig', '{}', ?2, 1)",
                    rusqlite::params![oid, format!("[\"{}\"]", blob.to_hex())],
                )?;
                Ok(())
            })
            .unwrap();
    }
    oid
}

/// Minimal loopback HTTP/1.1 mock server for S3, OCI, Release, and Smart-HTTP Git contracts.
#[allow(dead_code)]
pub struct MockHttp {
    pub addr: String,
    socket_addr: std::net::SocketAddr,
    accepted: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[allow(dead_code)]
impl MockHttp {
    pub fn socket_addr(&self) -> std::net::SocketAddr {
        self.socket_addr
    }

    pub fn accepted_conns(&self) -> u64 {
        self.accepted.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn reset_accepted(&self) {
        self.accepted.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn start(
        handler: impl Fn(&str, &str, &[u8]) -> (u16, Vec<(&'static str, String)>, Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        Self::start_headers(move |m, p, _h, b| {
            let (st, hdrs, out) = handler(m, p, b);
            (st, hdrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), out)
        })
    }

    pub fn start_headers(
        handler: impl Fn(&str, &str, &[(String, String)], &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket_addr = listener.local_addr().unwrap();
        let addr = socket_addr.to_string();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stop_bg, acc_bg, handler) = (stop.clone(), accepted.clone(), std::sync::Arc::new(handler));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                acc_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let h = handler.clone();
                std::thread::spawn(move || {
                    let mut r = BufReader::new(stream);
                    let mut first = String::new();
                    if r.read_line(&mut first).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = first.split_whitespace();
                    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                    let mut len = 0usize;
                    let mut req_hdrs = Vec::new();
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            let (kl, vt) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
                            if kl == "content-length" {
                                len = vt.parse().unwrap_or(0);
                            }
                            req_hdrs.push((kl, vt));
                        }
                    }
                    let mut body = vec![0u8; len];
                    if len > 0 && r.read_exact(&mut body).is_err() {
                        return;
                    }
                    let (status, hdrs, reply) = h(method, path, &req_hdrs, &body);
                    let mut s = r.into_inner();
                    let _ = write!(s, "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n", reply.len());
                    for (k, v) in hdrs {
                        let _ = write!(s, "{k}: {v}\r\n");
                    }
                    let _ = s.write_all(b"\r\n");
                    if method != "HEAD" {
                        let _ = s.write_all(&reply);
                    }
                });
            }
        });
        Self { addr, socket_addr, accepted, stop }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(&self.addr);
    }
}

/// In-memory HTTP S3 bucket server supporting `HEAD`, `GET`, `PUT` with ETag.
#[allow(dead_code)]
pub fn start_mock_s3() -> MockHttp {
    let store: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>> = Default::default();
    MockHttp::start(move |method, path, body| {
        let mut map = store.lock().unwrap();
        match method {
            "HEAD" => match map.get(path) {
                Some(b) => (200, vec![("ETag", format!("\"{}\"", b.len()))], vec![]),
                None => (404, vec![], vec![]),
            },
            "GET" => match map.get(path) {
                Some(b) => (200, vec![("ETag", format!("\"{}\"", b.len()))], b.clone()),
                None => (404, vec![], vec![]),
            },
            "PUT" => {
                map.insert(path.to_string(), body.to_vec());
                (200, vec![("ETag", format!("\"{}\"", body.len()))], vec![])
            }
            _ => (405, vec![], vec![]),
        }
    })
}

/// Minimal OCI v1.1 registry mock supporting stateful `HEAD /blobs` (404 before upload, 200 after),
/// `POST /blobs/uploads/`, and `PUT` blob/manifest.
#[allow(dead_code)]
pub fn start_mock_oci() -> MockHttp {
    let blobs: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>> = Default::default();
    MockHttp::start(move |method, path, _| {
        let mut set = blobs.lock().unwrap();
        match method {
            "HEAD" => {
                let dig = path.rsplit('/').next().unwrap_or("");
                if set.contains(dig) { (200, vec![], vec![]) } else { (404, vec![], vec![]) }
            }
            "POST" if path.contains("/blobs/uploads") => (202, vec![("Location", format!("{path}u1"))], vec![]),
            "PUT" => {
                if let Some((_, q)) = path.split_once("digest=") {
                    set.insert(q.split('&').next().unwrap_or("").to_string());
                }
                (201, vec![], vec![])
            }
            _ => (404, vec![], vec![]),
        }
    })
}

/// Smart HTTP Git server backed by `git http-backend`, supporting `ls-remote`, `fetch`, and `push`.
#[allow(dead_code)]
pub fn start_mock_git_http(bare: PathBuf) -> MockHttp {
    use std::io::Write;
    let _ =
        std::process::Command::new("git").args(["--git-dir"]).arg(&bare).args(["config", "http.receivepack", "true"]).status();
    let root = bare.parent().unwrap().to_path_buf();
    let repo_name = bare.file_name().unwrap().to_string_lossy().into_owned();
    let exec_dir = std::process::Command::new("git")
        .arg("--exec-path")
        .output()
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .expect("git --exec-path");
    let backend = exec_dir.join(if cfg!(windows) { "git-http-backend.exe" } else { "git-http-backend" });
    MockHttp::start_headers(move |method, path, req_hdrs, body| {
        let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
        let mapped = if let Some(rest) = path_only.strip_prefix("/repo.git") {
            format!("/{repo_name}{rest}")
        } else {
            path_only.to_string()
        };
        let ct = req_hdrs.iter().find(|(k, _)| k == "content-type").map(|(_, v)| v.as_str()).unwrap_or("");
        let mut cmd = std::process::Command::new(&backend);
        cmd.env("GIT_PROJECT_ROOT", &root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", &mapped)
            .env("QUERY_STRING", query)
            .env("REQUEST_METHOD", method)
            .env("CONTENT_TYPE", ct)
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("REMOTE_USER", "test")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return (500, vec![], vec![]);
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(body);
        }
        let Ok(out) = child.wait_with_output() else { return (500, vec![], vec![]) };
        let sep = out
            .stdout
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| (p, 4))
            .or_else(|| out.stdout.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2)));
        let Some((pos, skip)) = sep else { return (500, vec![], vec![]) };
        let mut status = 200u16;
        let mut hdrs = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout[..pos]).lines() {
            if let Some((k, v)) = line.split_once(':') {
                let (kt, vt) = (k.trim(), v.trim());
                if kt.eq_ignore_ascii_case("status") {
                    status = vt.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(200);
                } else {
                    hdrs.push((kt.to_string(), vt.to_string()));
                }
            }
        }
        (status, hdrs, out.stdout[pos + skip..].to_vec())
    })
}

/// Minimal Layr Cloud release server supporting `PUT`, `GET /p/layr/release/<tag>`, and archive download.
#[allow(dead_code)]
pub fn start_mock_release_server(fake_tar_gz: Vec<u8>) -> MockHttp {
    use sha2::Digest;
    let sha = hex::encode(sha2::Sha256::digest(&fake_tar_gz));
    let slug = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("macos", "aarch64") => "macos-aarch64",
        ("macos", "x86_64") => "macos-x86_64",
        _ => "linux-x86_64",
    };
    let asset_name = format!("layr-v9.9.9-{slug}.tar.gz");
    let list_json = serde_json::to_vec(&serde_json::json!({
        "version": "v9.9.9",
        "files": [{ "name": asset_name, "size": fake_tar_gz.len(), "sha256": sha }]
    }))
    .unwrap();
    MockHttp::start(move |method, path, _| match method {
        "PUT" => (200, vec![], b"{}".to_vec()),
        "GET" if path.ends_with(".tar.gz") => (200, vec![], fake_tar_gz.clone()),
        "GET" => (200, vec![("Content-Type", "application/json".into())], list_json.clone()),
        _ => (405, vec![], vec![]),
    })
}

/// Build a valid `.tar.gz` containing a single executable `layr` member for `sys update` tests.
#[allow(dead_code)]
pub fn make_fake_layr_tar_gz() -> Vec<u8> {
    let payload = b"#!/bin/sh\necho layr 9.9.9\n";
    let mut hdr = [0u8; 512];
    hdr[..4].copy_from_slice(b"layr");
    hdr[100..108].copy_from_slice(b"0000755\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    hdr[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let csum: u32 = hdr.iter().map(|&b| b as u32).sum();
    hdr[148..156].copy_from_slice(format!("{csum:06o}\0 ").as_bytes());
    let mut tar = Vec::with_capacity(2048);
    tar.extend_from_slice(&hdr);
    tar.extend_from_slice(payload);
    tar.resize(1024 + 1024, 0);
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut enc, &tar).unwrap();
    enc.finish().unwrap()
}
