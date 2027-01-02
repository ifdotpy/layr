//! Test-side anti-bypass infrastructure:
//! - [`CountingRelay`]: byte-counting TCP forwarder placed in front of every mock and `PeerServer`.
//! - [`ShimBinDir`]: `PATH`-only logging tool wrappers cross-checked against `Cost::ExecTools`.
//! - [`SubreaperGuard`]: Linux `PR_SET_CHILD_SUBREAPER` + live-descendant detector.
//! - [`assert_no_egress_netns_if_caged`]: verifies `lo`-only interfaces via `ip -o link` (never `/sys/class/net`).

#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use std::process::Command;
#[cfg(unix)]
use std::{
    fs,
    path::{Path, PathBuf},
};
use std::{
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU64, AtomicUsize,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
    thread,
    time::{Duration, Instant},
};

/// External wire statistics measured strictly at the [`CountingRelay`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireStats {
    pub sent: u64,
    pub received: u64,
    pub connects: u64,
}

fn copy_counted(mut rd: TcpStream, mut wr: TcpStream, counter: Arc<AtomicU64>) {
    let mut buf = [0u8; 16 * 1024];
    while let Ok(n) = rd.read(&mut buf) {
        if n == 0 {
            break;
        }
        counter.fetch_add(n as u64, Relaxed);
        if wr.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = wr.shutdown(Shutdown::Write);
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Release);
    }
}

/// Transparent loopback TCP relay counting exact bytes sent, received, and TCP connections.
pub struct CountingRelay {
    local_addr: SocketAddr,
    sent: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
    connects: Arc<AtomicU64>,
    active_conns: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl CountingRelay {
    pub fn start(upstream: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("bind counting TCP relay")?;
        let local_addr = listener.local_addr()?;
        let (sent, received, connects, active_conns, stop) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (s_bg, r_bg, c_bg, a_bg, stop_bg) =
            (sent.clone(), received.clone(), connects.clone(), active_conns.clone(), stop.clone());
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                if stop_bg.load(Acquire) {
                    break;
                }
                c_bg.fetch_add(1, Relaxed);
                a_bg.fetch_add(1, Release);
                let guard = ConnGuard(a_bg.clone());
                let (s_c, r_c) = (s_bg.clone(), r_bg.clone());
                thread::spawn(move || {
                    let _guard = guard;
                    let Ok(server) = TcpStream::connect(upstream) else { return };
                    let _ = (client.set_nodelay(true), server.set_nodelay(true));
                    let (Ok(c_rd), Ok(s_wr)) = (client.try_clone(), server.try_clone()) else { return };
                    let t1 = thread::spawn(move || copy_counted(c_rd, s_wr, s_c));
                    copy_counted(server, client, r_c);
                    let _ = t1.join();
                });
            }
        });
        Ok(Self { local_addr, sent, received, connects, active_conns, stop })
    }

    fn wait_idle(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.active_conns.load(Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn addr_string(&self) -> String {
        self.local_addr.to_string()
    }
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.local_addr)
    }
    pub fn peer_url(&self) -> String {
        format!("peer://{}", self.local_addr)
    }
    pub fn snapshot(&self) -> WireStats {
        self.wait_idle(Duration::from_secs(2));
        WireStats { sent: self.sent.load(Relaxed), received: self.received.load(Relaxed), connects: self.connects.load(Relaxed) }
    }
    pub fn reset(&self) {
        self.wait_idle(Duration::from_secs(2));
        self.sent.store(0, Relaxed);
        self.received.store(0, Relaxed);
        self.connects.store(0, Relaxed);
    }
}

impl Drop for CountingRelay {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        let _ = TcpStream::connect(self.local_addr);
    }
}

/// Directory containing logging `PATH` wrappers for external tools (`git`, `aws`, `sh`, `cc`, ...).
#[cfg(unix)]
pub struct ShimBinDir {
    dir: PathBuf,
    log_file: PathBuf,
}

#[cfg(unix)]
impl ShimBinDir {
    const TOOLS: &'static [&'static str] = &[
        "git",
        "sh",
        "bash",
        "echo",
        "true",
        "false",
        "cat",
        "wc",
        "cp",
        "rm",
        "mkdir",
        "touch",
        "test",
        "printf",
        "tar",
        "cc",
        "clang",
        "gcc",
        "cargo",
        "rustc",
        "ninja",
        "fusermount3",
        "fusermount",
        "aws",
    ];

    pub fn create(base: &Path) -> Result<Self> {
        let me = Self { dir: base.join("shim-bin"), log_file: base.join("shim-exec.log") };
        fs::create_dir_all(&me.dir)?;
        me.reset()?;
        let orig_path = std::env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<PathBuf> = std::env::split_paths(&orig_path).collect();
        for &tool in Self::TOOLS {
            if let Some(real) = dirs.iter().map(|d| d.join(tool)).find(|p| p.is_file()) {
                let escaped = real.display().to_string().replace('\'', "'\\''");
                me.install_logged_script(tool, &format!("exec '{escaped}' \"$@\""))?;
            }
        }
        Ok(me)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn reset(&self) -> Result<()> {
        Ok(fs::write(&self.log_file, b"")?)
    }

    /// Install a logged wrapper script (also used for custom `aws`/`clang` shims).
    pub fn install_logged_script(&self, tool: &str, body_after_log: &str) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let p = self.dir.join(tool);
        let log_q = self.log_file.display().to_string().replace('\'', "'\\''");
        fs::write(&p, format!("#!/bin/sh\nprintf '%s\\n' '{tool}' >> '{log_q}'\n{body_after_log}\n"))?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
        Ok(p)
    }

    pub fn executed_tools(&self) -> Vec<String> {
        fs::read_to_string(&self.log_file).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(ToOwned::to_owned).collect()
    }
}

/// On Linux, verify via `ip -o link show up` (NOT `/sys/class/net`) that only `lo` is UP when `LAYR_NETNS_CAGE=1`.
pub fn assert_no_egress_netns_if_caged() -> Result<()> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("LAYR_NETNS_CAGE").is_some() {
        let out = Command::new("ip").args(["-o", "link", "show", "up"]).output().context("run `ip -o link show up`")?;
        if !out.status.success() {
            bail!("`ip -o link show up` failed inside LAYR_NETNS_CAGE");
        }
        let non_lo: Vec<_> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split(':').nth(1).map(|n| n.trim().split('@').next().unwrap_or("").to_string()))
            .filter(|n| !n.is_empty() && n != "lo")
            .collect();
        if !non_lo.is_empty() {
            bail!("LAYR_NETNS_CAGE active but non-loopback UP interfaces exist: {non_lo:?}");
        }
    }
    Ok(())
}

/// Enables Linux `PR_SET_CHILD_SUBREAPER` under per-test process isolation (`NEXTEST_RUN_ID`)
/// so leaked orphaned descendants are reparented and caught without harming `cargo test` siblings.
pub struct SubreaperGuard {
    #[cfg(target_os = "linux")]
    active: bool,
}

impl SubreaperGuard {
    pub fn arm() -> Self {
        #[cfg(target_os = "linux")]
        {
            let active = std::env::var_os("NEXTEST_RUN_ID").is_some();
            if active {
                unsafe {
                    let _ = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
                }
            }
            Self { active }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    /// Reap zombies and report/kill any still-alive orphaned descendant PIDs across multi-pass sweeps.
    pub fn reap_orphans(&self) -> usize {
        #[cfg(target_os = "linux")]
        {
            if !self.active {
                return 0;
            }
            let drain = || {
                let mut st: libc::c_int = 0;
                while unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) } > 0 {}
            };
            let list_children = || -> Vec<libc::pid_t> {
                let mut live = Vec::new();
                for entry in fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
                    for tok in fs::read_to_string(entry.path().join("children")).unwrap_or_default().split_whitespace() {
                        if let Ok(pid) = tok.parse::<libc::pid_t>()
                            && pid > 0
                            && !live.contains(&pid)
                        {
                            live.push(pid);
                        }
                    }
                }
                live
            };
            // Brief grace poll so a child already in kernel exit isn't flagged as leaked.
            let grace = Instant::now() + Duration::from_millis(150);
            loop {
                drain();
                if list_children().is_empty() || Instant::now() >= grace {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let mut killed_total = 0usize;
            for _ in 0..8 {
                drain();
                let live = list_children();
                if live.is_empty() {
                    break;
                }
                killed_total += live.len();
                for pid in live {
                    unsafe {
                        let _ = libc::kill(pid, libc::SIGKILL);
                        let mut st: libc::c_int = 0;
                        let _ = libc::waitpid(pid, &mut st, 0);
                    }
                }
            }
            drain();
            killed_total
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }
}

impl Drop for SubreaperGuard {
    fn drop(&mut self) {
        let _ = self.reap_orphans();
    }
}
