//! Unified, compile-time-total, closed-vector cost & network contract suite.
//!
//! Compile-time invariants enforced here:
//! - Every variant of `Leaf::ALL` (101 leaves, verified 1:1 with `Cli::command()` in `main.rs`)
//!   has at least one contract `Row`.
//! - Every variant of `NetOp::ALL` (30 network ops) is declared in at least one `Row`.
//! - Every `Row` validates its `Cell`/`NetOpCell`/`WireCell`/`Witness` entries in `const`.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use layr_core::{CommitOptions, Repo};
use layr_objects::cost::{Bank, Cost, NetOp};
use layr_testkit::cost::{
    Cell, HomeSnapshot, LedgerHandle, NetOpCell, Requires, WireCell, Witness, check_bank, check_net_ops, check_substrate_global,
    check_wire, check_witnesses, validate_cells, validate_net_ops, validate_wire, validate_witnesses,
};
use layr_testkit::relay::{CountingRelay, ShimBinDir, SubreaperGuard, WireStats, assert_no_egress_netns_if_caged};
use layr_testkit::{Backend, Outcome, Sandbox, TestConfig};

use crate::support::{MockHttp, layr_bin};

include!("leaves.rs");

mod caches;
mod fs_pillar;
mod network;
mod surface;
mod vcs;
mod workflows;

pub const WORLD_N: usize = 4;
pub const WORLD_2N: usize = 8;

/// Complete, compile-time-validated contract row.
pub struct Row {
    pub name: &'static str,
    pub leaf: Leaf,
    pub requires: Requires,
    pub init_repo: bool,
    pub custom_sizes: Option<(usize, usize)>,
    pub scene: fn(&mut World) -> Result<Shot>,
    pub cli: &'static [Cell],
    pub host: &'static [Cell],
    pub node: &'static [Cell],
    pub cc: &'static [Cell],
    pub peer: &'static [Cell],
    pub ops: &'static [NetOpCell],
    pub wire: &'static [WireCell],
    pub witness: &'static [Witness],
    pub primary_bank: Bank,
}

impl Row {
    pub const fn validated(self) -> Self {
        validate_cells(self.cli);
        validate_cells(self.host);
        validate_cells(self.node);
        validate_cells(self.cc);
        validate_cells(self.peer);
        validate_net_ops(self.ops);
        validate_wire(self.wire);
        validate_witnesses(self.witness);
        self
    }
}

#[macro_export]
macro_rules! contract_cells {
    (@acc [$($out:expr,)*]) => { &[$($out),*] };
    (@acc [$($out:expr,)*] $c:ident : debt($a:literal => $b:literal, $issue:literal) $(, $($rest:tt)*)?) => {
        $crate::contract_cells!(@acc [$($out,)* layr_testkit::Cell::debt(layr_objects::cost::Cost::$c, $a, $b, $issue),] $($($rest)*)?)
    };
    (@acc [$($out:expr,)*] $c:ident : $a:literal => $b:literal $(, $($rest:tt)*)?) => {
        $crate::contract_cells!(@acc [$($out,)* layr_testkit::Cell::grows(layr_objects::cost::Cost::$c, $a, $b),] $($($rest)*)?)
    };
    (@acc [$($out:expr,)*] $c:ident : $v:literal $(, $($rest:tt)*)?) => {
        $crate::contract_cells!(@acc [$($out,)* layr_testkit::Cell::flat(layr_objects::cost::Cost::$c, $v),] $($($rest)*)?)
    };
    ($($tt:tt)*) => { $crate::contract_cells!(@acc [] $($tt)*) };
}

#[macro_export]
macro_rules! contract_rows {
    (
        $(
            row $name:ident (
                leaf: $leaf:ident
                $(, requires: $req:ident)?
                $(, init_repo: $init:expr)?
                $(, sizes: ($sn:expr, $sn2:expr))?
                $(, primary_bank: $pbank:ident)?
            ) {
                scene: $scene:expr,
                $(cli: { $($cli_tt:tt)* },)?
                $(host: { $($host_tt:tt)* },)?
                $(node: { $($node_tt:tt)* },)?
                $(cc: { $($cc_tt:tt)* },)?
                $(peer: { $($peer_tt:tt)* },)?
                $(ops: { $($oc:ident : $ov:tt $(=> $ov2:tt)?),* $(,)? },)?
                $(wire: { $($wc:ident : $wv:tt $(=> $wv2:tt)?),* $(,)? },)?
                witness: [ $($w:expr),+ $(,)? ],
            }
        )*
    ) => {
        pub const ROWS: &[super::Row] = &[
            $(
                super::Row {
                    name: stringify!($name),
                    leaf: super::Leaf::$leaf,
                    requires: contract_rows!(@opt_req $($req)?),
                    init_repo: contract_rows!(@opt_bool true $(, $init)?),
                    custom_sizes: contract_rows!(@opt_sizes $(($sn, $sn2))?),
                    scene: $scene,
                    cli: contract_rows!(@opt_cells $($($cli_tt)*)?),
                    host: contract_rows!(@opt_cells $($($host_tt)*)?),
                    node: contract_rows!(@opt_cells $($($node_tt)*)?),
                    cc: contract_rows!(@opt_cells $($($cc_tt)*)?),
                    peer: contract_rows!(@opt_cells $($($peer_tt)*)?),
                    ops: &[ $($($crate::contract_rows!(@op $oc : $ov $(=> $ov2)?)),*)? ],
                    wire: &[ $($($crate::contract_rows!(@wire $wc : $wv $(=> $wv2)?)),*)? ],
                    witness: &[ $($w),+ ],
                    primary_bank: contract_rows!(@opt_bank $($pbank)?),
                }.validated(),
            )*
        ];

        $(
            #[test]
            fn $name() {
                super::run_row(ROWS.iter().find(|r| r.name == stringify!($name)).unwrap());
            }
        )*
    };
    (@op $op:ident : $v:literal) => { layr_testkit::NetOpCell::flat(layr_objects::cost::NetOp::$op, $v) };
    (@op $op:ident : $a:literal => $b:literal) => { layr_testkit::NetOpCell::grows(layr_objects::cost::NetOp::$op, $a, $b) };
    (@wire $m:ident : $v:literal) => { layr_testkit::WireCell::flat(layr_testkit::WireMetric::$m, $v) };
    (@wire $m:ident : $a:literal => $b:literal) => { layr_testkit::WireCell::grows(layr_testkit::WireMetric::$m, $a, $b) };
    (@opt_req) => { layr_testkit::Requires::Any };
    (@opt_req $r:ident) => { layr_testkit::Requires::$r };
    (@opt_bool $def:expr) => { $def };
    (@opt_bool $_def:expr, $val:expr) => { $val };
    (@opt_sizes) => { None };
    (@opt_sizes ($a:expr, $b:expr)) => { Some(($a, $b)) };
    (@opt_bank) => { layr_objects::cost::Bank::Cli };
    (@opt_bank $b:ident) => { layr_objects::cost::Bank::$b };
    (@opt_cells) => { &[] };
    (@opt_cells $($tt:tt)+) => { $crate::contract_cells!($($tt)+) };
}

fn stop_child(child: &mut Child, timeout: Duration) -> (Option<std::process::ExitStatus>, bool) {
    if let Ok(Some(st)) = child.try_wait() {
        return (Some(st), false);
    }
    let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            return (Some(st), false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    (child.wait().ok(), true)
}

const PINNED_ENV: &[(&str, &str)] = &[
    ("HOSTNAME", "layr-test"),
    ("USER", "layr-test"),
    ("LAYR_REAPER_INTERVAL_SECS", "0"),
    ("LAYR_SYNC_INTERVAL_SECS", "0"),
    ("GIT_AUTHOR_NAME", "layr-test"),
    ("GIT_AUTHOR_EMAIL", "layr-test@example.invalid"),
    ("GIT_COMMITTER_NAME", "layr-test"),
    ("GIT_COMMITTER_EMAIL", "layr-test@example.invalid"),
];

fn base_bg_layr_cmd(home: &Path, layr_root: Option<&Path>) -> Command {
    let mut cmd = Command::new(layr_bin());
    layr_testkit::sandbox::scrub_hostile_env(&mut cmd);
    cmd.env("HOME", home).env("LAYR_HOME", home).arg("--home").arg(home).stdin(Stdio::null());
    for &(k, v) in PINNED_ENV {
        cmd.env(k, v);
    }
    if let Some(root) = layr_root {
        cmd.env("LAYR_ROOT", root);
    }
    cmd
}

pub fn wait_host_control(home: &Path, mut child: Option<&mut Child>) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(c) = child.as_deref_mut()
            && let Some(st) = c.try_wait()?
        {
            bail!("local layr daemon exited early: {st}");
        }
        if let Ok(raw) = fs::read_to_string(home.join("host.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(addr) = v["control_addr"].as_str()
            && !addr.is_empty()
            && Path::new(addr).exists()
        {
            return Ok(addr.to_owned());
        }
        anyhow::ensure!(Instant::now() < deadline, "timed out waiting for local daemon host.json");
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn read_first_line(stdout: &mut BufReader<std::process::ChildStdout>) -> Result<String> {
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    Ok(line)
}

/// Real child `layr daemon start --role peer` (or `trust pair`) behind a [`CountingRelay`] with its own ledger.
pub struct ChildPeer {
    pub home: PathBuf,
    pub child: Child,
    pub ledger: LedgerHandle,
    pub relay: CountingRelay,
    pub peer_id: String,
}

impl ChildPeer {
    pub fn snapshot(&self) -> HomeSnapshot {
        self.ledger.read_snapshot()
    }
}

impl Drop for ChildPeer {
    fn drop(&mut self) {
        let _ = stop_child(&mut self.child, Duration::from_secs(5));
    }
}

/// Real child `layr daemon start --role local` with its own pre-attached ledger (measuring Host + Cc).
pub struct LiveDaemon {
    pub child: Child,
    pub ledger: LedgerHandle,
    pub home: PathBuf,
}

impl Drop for LiveDaemon {
    fn drop(&mut self) {
        let _ = stop_child(&mut self.child, Duration::from_secs(5));
        let home = fs::canonicalize(&self.home).unwrap_or_else(|_| self.home.clone());
        if let Ok(rows) = layr_objects::mountinfo::read() {
            for row in rows.iter().filter(|r| r.mount_point.starts_with(&home) && r.source.starts_with("layr:")) {
                let _ = Command::new("fusermount3").arg("-uz").arg(&row.mount_point).status();
            }
        }
    }
}

/// Mock HTTP endpoint wrapped behind a [`CountingRelay`] for endpoint reconciliation.
pub struct RelayedMock {
    pub mock: MockHttp,
    pub relay: CountingRelay,
}

/// Unforgeable measured execution result returned ONLY by `World` execution methods.
/// All fields are private to `contracts::mod` so no scene can forge wire/ledger stats.
pub struct Shot {
    outcome: Outcome,
    work_dir: PathBuf,
    home_snap: HomeSnapshot,
    peer_snap: Option<HomeSnapshot>,
    wire: WireStats,
    shim_execs: usize,
    expected_mock_accepted: Option<u64>,
    actual_mock_accepted: Option<u64>,
    abnormal_exit: Option<String>,
}

/// Strictly linear-in-`N` live test world (`N + 1` files, `N + 1` commits, `N` root-forked sibling lines).
/// Field order matters: child services (`daemon`, `peer`, `relayed_mock`) MUST precede `sb` so they
/// terminate and unmount FUSE trees BEFORE `Sandbox::drop` deletes the temp directory.
pub struct World {
    pub daemon: Option<LiveDaemon>,
    pub peer: Option<ChildPeer>,
    pub relayed_mock: Option<RelayedMock>,
    pub sb: Sandbox,
    pub n: usize,
    pub main: PathBuf,
    pub shims: ShimBinDir,
    pub extra_env: Vec<(String, String)>,
}

fn pin_peer_name(home: &Path, name: &str) -> Result<layr_core::GlobalConfig> {
    let mut cfg = layr_core::GlobalConfig::load_or_init(home)?;
    cfg.peer.name = name.to_owned();
    cfg.save(home)?;
    Ok(cfg)
}

impl World {
    pub fn build(label: &str, n: usize, init_repo: bool, backend: Backend) -> Result<Self> {
        let sb = Sandbox::new_for_backend(label, backend)?;
        let _ = pin_peer_name(sb.home(), "layr-test")?;
        let shims = ShimBinDir::create(sb.dir())?;
        let main = sb.home().join("projects/demo/lines/main");
        if init_repo {
            let repo = Repo::init(sb.home(), "demo")?;
            let commit_opts =
                |msg: String| CommitOptions { message: msg, author: Some("layr-test".into()), ..Default::default() };
            fs::write(main.join("root.txt"), "root\n")?;
            let root_oid = repo.commit("main", commit_opts("c0".into()))?[0].oid.clone();
            repo.set_ref("main", "refs/tags/v0", &root_oid, true)?;
            // Create `N` files inside `pkg/` once so `pkg`'s subtree OID is reused across `c2..cN` (strictly O(N)).
            fs::create_dir_all(main.join("pkg"))?;
            for i in 0..n {
                fs::write(main.join(format!("pkg/f_{i:02}.rs")), format!("pub const V_{i}: usize = {i};\n"))?;
            }
            for i in 1..=n {
                fs::write(main.join("history.txt"), format!("step {i}\n"))?;
                if i == 2 {
                    fs::write(main.join("bad.flag"), "bad\n")?;
                }
                let oid = repo.commit("main", commit_opts(format!("c{i}")))?[0].oid.clone();
                repo.set_ref("main", &format!("refs/tags/v{i}"), &oid, true)?;
            }
            for i in 0..n {
                let _ = repo.line_new_with_options(&format!("sib_{i:02}"), Some(&root_oid), None, true)?;
            }
        }
        Ok(Self { daemon: None, peer: None, relayed_mock: None, sb, n, main, shims, extra_env: vec![] })
    }

    pub fn main_layr<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&self, args: I) -> Result<Shot> {
        self.layr(Some(&self.main), args)
    }
    pub fn setup_main<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&self, args: I) -> Result<Outcome> {
        self.setup_layr(Some(&self.main), args)
    }
    pub fn write_sb(&self, rel: &str, data: impl AsRef<[u8]>) -> Result<PathBuf> {
        let p = self.sb.dir().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, data)?;
        Ok(p)
    }
    pub fn home(&self) -> &Path {
        self.sb.home()
    }
    pub fn line(&self, name: &str) -> PathBuf {
        self.sb.home().join("projects/demo/lines").join(name)
    }
    pub fn env(&mut self, k: impl Into<String>, v: impl Into<String>) {
        let key = k.into();
        assert_ne!(key, "PATH", "contract scenes may not override PATH (ShimBinDir owns PATH)");
        self.extra_env.push((key, v.into()));
    }

    pub fn warm_stat_cache(&self) -> Result<()> {
        self.advance_tick()?;
        self.setup_layr(Some(&self.main), ["status", "--json"]).map(|_| ())
    }

    pub fn advance_tick(&self) -> Result<()> {
        let tick = self.sb.dir().join(".tick");
        fs::write(&tick, b"t")?;
        anyhow::ensure!(layr_objects::fsutil::advance_clock_marker(&tick).is_some(), "clock marker failed to advance");
        Ok(())
    }

    pub fn setup_layr<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&self, cwd: Option<&Path>, args: I) -> Result<Outcome> {
        self.apply_env(self.sb.layr(layr_bin(), cwd, args)).ok()
    }
    fn apply_env(&self, mut cmd: layr_testkit::Cmd) -> layr_testkit::Cmd {
        for &(k, v) in PINNED_ENV {
            cmd = cmd.env(k, v);
        }
        for (k, v) in &self.extra_env {
            cmd = cmd.env(k, v);
        }
        cmd
    }

    fn spawn_relayed_peer(
        &self,
        dir_prefix: &str,
        name: &str,
        args: &[&str],
    ) -> Result<(ChildPeer, layr_core::GlobalConfig, serde_json::Value)> {
        let peer_home = self.sb.dir().join(format!("{dir_prefix}-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&peer_home)?;
        let peer_cfg = pin_peer_name(&peer_home, name)?;
        let ledger = LedgerHandle::create(&peer_home)?;
        let mut child = base_bg_layr_cmd(&peer_home, None)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn child layr ({dir_prefix})"))?;
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let first = read_first_line(&mut stdout)?;
        let v: serde_json::Value = serde_json::from_str(&first).with_context(|| format!("parse peer JSON: {first:?}"))?;
        let addr: SocketAddr = v["listen_addr"].as_str().context("missing listen_addr")?.parse()?;
        let peer_id = v["peer_id"].as_str().context("missing peer_id")?.to_owned();
        let relay = CountingRelay::start(addr)?;
        std::thread::spawn(move || {
            let mut sink = String::new();
            while stdout.read_line(&mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });
        Ok((ChildPeer { home: peer_home, child, ledger, relay, peer_id }, peer_cfg, v))
    }

    /// Spawn a real child `layr daemon start --role peer` in its own `LAYR_HOME` behind a `CountingRelay`.
    pub fn start_peer(&mut self) -> Result<String> {
        let (peer, peer_cfg, _) = self.spawn_relayed_peer(
            "peer-home",
            "layr-test-peer",
            &["--json", "daemon", "start", "--role", "peer", "--listen", "127.0.0.1:0", "--gc-interval-secs", "0"],
        )?;
        let client_cfg = layr_core::GlobalConfig::load_or_init(self.home())?;
        let reg = |home: &Path, p: &layr_core::LocalPeerConfig| -> Result<()> {
            layr_core::ProjectDb::open(home.join("peers.sqlite"))?.write(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO peers(peer_id, name, pub_sign, pub_box, caps_json, added_at)
                     VALUES (?1, ?2, ?3, ?4, '[\"read\",\"write\",\"run\",\"layer:*\"]', 1)",
                    rusqlite::params![p.id, p.name, p.sign_public_b64, p.box_public_b64],
                )?;
                Ok(())
            })
        };
        reg(&peer.home, &client_cfg.peer)?;
        reg(self.home(), &peer_cfg.peer)?;
        let remote_name = "hub".to_string();
        let mut gcfg = layr_core::GlobalConfig::load_or_init(self.home())?;
        let policy = layr_core::RemotePolicyConfig {
            url: peer.relay.peer_url(),
            priority: 1,
            caches: layr_core::CacheSyncPolicy::OnDemand,
            layers: vec!["*".into()],
            peer_id: Some(peer.peer_id.clone()),
            auth_token: None,
            sync: layr_core::SyncMode::Manual,
        };
        gcfg.remotes.insert(remote_name.clone(), policy.clone());
        gcfg.save(self.home())?;
        if self.main.exists() {
            let repo = Repo::open(self.home(), "demo")?;
            let mut rcfg = repo.load_repo_config()?;
            rcfg.remotes.insert(remote_name.clone(), policy);
            repo.save_repo_config(&rcfg)?;
        }
        self.peer = Some(peer);
        Ok(remote_name)
    }

    /// Spawn a real child `layr trust pair` on its own `LAYR_HOME` with its own ledger behind a `CountingRelay`.
    pub fn start_pair_server(&mut self) -> Result<(String, String)> {
        let (peer, _, v) =
            self.spawn_relayed_peer("pair-home", "layr-test-pair", &["--json", "trust", "pair", "--listen", "127.0.0.1:0"])?;
        let code = v["pair_code"].as_str().context("missing pair_code")?.to_owned();
        let relay_url = peer.relay.url("");
        self.peer = Some(peer);
        Ok((relay_url, code))
    }

    pub fn peer_url(&self) -> String {
        self.peer.as_ref().expect("start_peer must be called first").relay.peer_url()
    }

    pub fn start_local_daemon(&mut self) -> Result<String> {
        let ledger = LedgerHandle::create(self.home())?;
        let mut cmd = base_bg_layr_cmd(self.home(), Some(self.sb.layr_root()));
        cmd.args(["daemon", "start", "--role", "local", "--listen", "127.0.0.1:0"]).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().context("spawn local layr daemon")?;
        let control_addr = wait_host_control(self.home(), Some(&mut child)).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
        self.daemon = Some(LiveDaemon { child, ledger, home: self.home().to_path_buf() });
        Ok(control_addr)
    }

    pub fn attach_mock(&mut self, mock: MockHttp) -> Result<String> {
        let relay = CountingRelay::start(mock.socket_addr())?;
        let url = relay.url("");
        self.relayed_mock = Some(RelayedMock { mock, relay });
        Ok(url)
    }

    fn reset_probes(&self) -> Result<(Option<HomeSnapshot>, Option<HomeSnapshot>)> {
        self.shims.reset()?;
        if let Some(p) = &self.peer {
            p.ledger.wait_in_flight(Duration::from_secs(10))?;
            p.relay.reset();
        }
        if let Some(m) = &self.relayed_mock {
            m.mock.reset_accepted();
            m.relay.reset();
        }
        let daemon_before = if let Some(d) = &self.daemon {
            d.ledger.wait_in_flight(Duration::from_secs(10))?;
            d.ledger.reset_leaf();
            Some(d.ledger.read_snapshot())
        } else {
            None
        };
        Ok((daemon_before, self.peer.as_ref().map(ChildPeer::snapshot)))
    }

    fn collect_wire_and_peer(
        &self,
        peer_before: Option<HomeSnapshot>,
    ) -> Result<(Option<HomeSnapshot>, WireStats, Option<u64>, Option<u64>)> {
        let (mut wire, mut peer_snap, mut exp_acc, mut act_acc) = (WireStats::default(), None, None, None);
        if let Some(p) = &self.peer {
            p.ledger.wait_in_flight(Duration::from_secs(15))?;
            peer_snap = Some(p.snapshot().checked_delta(&peer_before.unwrap_or_default())?);
            let w = p.relay.snapshot();
            (wire.sent, wire.received, wire.connects) =
                (wire.sent + w.sent, wire.received + w.received, wire.connects + w.connects);
        }
        if let Some(m) = &self.relayed_mock {
            let w = m.relay.snapshot();
            (wire.sent, wire.received, wire.connects) =
                (wire.sent + w.sent, wire.received + w.received, wire.connects + w.connects);
            (exp_acc, act_acc) = (Some(w.connects), Some(m.mock.accepted_conns()));
        }
        Ok((peer_snap, wire, exp_acc, act_acc))
    }

    pub fn layr<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&self, cwd: Option<&Path>, args: I) -> Result<Shot> {
        self.layr_with(cwd, args, None, None)
    }
    pub fn layr_stdin<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(
        &self,
        cwd: Option<&Path>,
        args: I,
        stdin: impl Into<Vec<u8>>,
    ) -> Result<Shot> {
        self.layr_with(cwd, args, Some(stdin.into()), None)
    }
    pub fn layr_cc<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(&self, cwd: &Path, args: I) -> Result<Shot> {
        self.layr_with(Some(cwd), args, None, Some("layr-cc"))
    }

    fn finish_shot(
        &self,
        cwd: Option<&Path>,
        outcome: Outcome,
        home_snap: HomeSnapshot,
        peer_before: Option<HomeSnapshot>,
        abnormal_exit: Option<String>,
    ) -> Result<Shot> {
        let (peer_snap, wire, expected_mock_accepted, actual_mock_accepted) = self.collect_wire_and_peer(peer_before)?;
        Ok(Shot {
            outcome,
            work_dir: cwd.unwrap_or(&self.main).to_path_buf(),
            home_snap,
            peer_snap,
            wire,
            shim_execs: self.shims.executed_tools().len(),
            expected_mock_accepted,
            actual_mock_accepted,
            abnormal_exit,
        })
    }

    fn layr_with<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(
        &self,
        cwd: Option<&Path>,
        args: I,
        stdin: Option<Vec<u8>>,
        arg0: Option<&str>,
    ) -> Result<Shot> {
        let bin = layr_bin();
        layr_testkit::sandbox::verify_real_layr_binary(&bin, self.sb.dir())?;
        let (daemon_before, peer_before) = self.reset_probes()?;
        let own_ledger = self.daemon.is_none().then(|| LedgerHandle::create(self.home())).transpose()?;
        let mut cmd = self.apply_env(if let Some(a0) = arg0 {
            let mut c = self.sb.cmd(&bin, cwd, args);
            c.raw_mut().arg0(a0);
            c
        } else {
            self.sb.layr(&bin, cwd, args)
        });
        cmd = cmd.env("PATH", self.shims.dir());
        if let Some(bytes) = stdin {
            cmd = cmd.stdin(bytes);
        }
        let outcome = cmd.run()?;
        let home_snap = if let Some(l) = &own_ledger {
            l.drain(Duration::from_secs(30))?;
            l.read_snapshot()
        } else {
            let d = self.daemon.as_ref().unwrap();
            d.ledger.wait_in_flight(Duration::from_secs(30))?;
            d.ledger.read_snapshot().checked_delta(&daemon_before.unwrap_or_default())?
        };
        self.finish_shot(cwd, outcome, home_snap, peer_before, None)
    }

    pub fn long_lived_layr<I: IntoIterator<Item = S>, S: AsRef<OsStr>>(
        &self,
        cwd: Option<&Path>,
        args: I,
        wait_and_probe: impl FnOnce(&Path, &mut BufReader<std::process::ChildStdout>) -> Result<String>,
    ) -> Result<Shot> {
        use std::os::unix::process::ExitStatusExt;
        let bin = layr_bin();
        layr_testkit::sandbox::verify_real_layr_binary(&bin, self.sb.dir())?;
        let (_, peer_before) = self.reset_probes()?;
        let ledger = LedgerHandle::create(self.home())?;
        let mut cmd = base_bg_layr_cmd(self.home(), Some(self.sb.layr_root()));
        cmd.env("PATH", self.shims.dir()).args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().context("spawn long-lived layr command")?;
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let captured = wait_and_probe(self.home(), &mut stdout);
        let (stop_status, forced_kill) = stop_child(&mut child, Duration::from_secs(10));
        ledger.drain(Duration::from_secs(15))?;
        let mut stderr = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut se, &mut stderr);
        }
        let (status_code, success, abnormal_exit) = match (forced_kill, stop_status) {
            (true, _) => (None, false, Some("long-lived daemon ignored SIGTERM and required forced SIGKILL".into())),
            (false, Some(st)) if st.code().is_some() => (st.code(), st.code() == Some(0), None),
            (false, Some(st)) if st.signal() == Some(libc::SIGTERM) => (Some(0), true, None),
            (false, Some(st)) => (None, false, Some(format!("long-lived daemon crashed with signal {:?}", st.signal()))),
            (false, None) => (None, false, Some("long-lived daemon exit status unavailable".into())),
        };
        let outcome = Outcome { label: "long-lived".into(), status_code, success, stdout: captured?, stderr };
        self.finish_shot(cwd, outcome, ledger.read_snapshot(), peer_before, abnormal_exit)
    }
}

fn validate_shot(row: &Row, shot: &Shot, world_n: usize, doubled: bool, cow_fs: bool, errors: &mut Vec<String>) {
    let tag = if doubled { "2N" } else { "N" };
    if let Some(ref reason) = shot.abnormal_exit {
        errors.push(format!("[{tag}] {reason}"));
    }
    let expected_hash = row.leaf.hash();
    if shot.home_snap.leaf_hash != expected_hash {
        errors.push(format!(
            "[{tag}] root leaf mismatch: expected {:?} ({expected_hash:#x}), got {:#x}",
            row.leaf.path(),
            shot.home_snap.leaf_hash
        ));
    }
    for (name, bank, cells) in
        [("cli", Bank::Cli, row.cli), ("host", Bank::Host, row.host), ("node", Bank::Node, row.node), ("cc", Bank::Cc, row.cc)]
    {
        let def = u64::from(bank == row.primary_bank);
        check_bank(&format!("[{tag}].{name}"), &shot.home_snap, bank, cells, doubled, def, errors);
    }
    if let Some(ps) = &shot.peer_snap {
        check_bank(&format!("[{tag}].peer"), ps, Bank::Host, row.peer, doubled, 0, errors);
        let client_peer_ops: u64 =
            NetOp::ALL.iter().filter(|op| format!("{op:?}").starts_with("Peer")).map(|&op| shot.home_snap.net_op_total(op)).sum();
        let served = ps.get(Bank::Host, Cost::Served);
        if served != client_peer_ops {
            errors.push(format!("[{tag}] peer reconciliation: peer.Served={served} != client Peer* ops={client_peer_ops}"));
        }
    } else if !row.peer.is_empty() {
        errors.push(format!("[{tag}] row declares peer cells but scene started no ChildPeer"));
    }
    check_net_ops(&format!("[{tag}]"), &shot.home_snap, row.ops, doubled, errors);
    let total_ops: u64 = row.ops.iter().map(|c| c.expected(doubled)).sum();
    check_wire(&format!("[{tag}]"), shot.wire, row.wire, total_ops, doubled, errors);
    if let (Some(exp), Some(act)) = (shot.expected_mock_accepted, shot.actual_mock_accepted)
        && exp != act
    {
        errors.push(format!("[{tag}] mock reconciliation: relay.connects={exp} != mock.accepted={act}"));
    }
    let total_exec =
        shot.home_snap.get_total(Cost::ExecTools) + shot.peer_snap.as_ref().map_or(0, |p| p.get_total(Cost::ExecTools));
    if (shot.shim_execs as u64) > total_exec {
        errors.push(format!("[{tag}] PATH shims logged {} spawns but ledger ExecTools={total_exec}", shot.shim_execs));
    }
    check_substrate_global(&format!("[{tag}]"), &shot.home_snap, cow_fs, errors);
    check_witnesses(&shot.outcome, &shot.work_dir, row.witness, world_n, errors);
}

fn dump_shot(name: &str, tag: &str, shot: &Shot) {
    let fb = |s: &HomeSnapshot, b: Bank| -> String {
        Cost::ALL
            .iter()
            .filter(|&&c| layr_testkit::cost::is_budgeted(c) && s.get(b, c) > 0)
            .map(|&c| format!("{c:?}={}", s.get(b, c)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let ops: Vec<_> = NetOp::ALL
        .iter()
        .filter(|&&o| shot.home_snap.net_op_total(o) > 0)
        .map(|&o| format!("{o:?}={}", shot.home_snap.net_op_total(o)))
        .collect();
    let ps = shot.peer_snap.as_ref().map(|p| fb(p, Bank::Host)).unwrap_or_default();
    eprintln!(
        "COST_DUMP {name} [{tag}] cli=[{}] host=[{}] node=[{}] cc=[{}] peer=[{ps}] ops=[{}] wire=({}/{})",
        fb(&shot.home_snap, Bank::Cli),
        fb(&shot.home_snap, Bank::Host),
        fb(&shot.home_snap, Bank::Node),
        fb(&shot.home_snap, Bank::Cc),
        ops.join(", "),
        shot.wire.sent,
        shot.wire.received
    );
}

/// Execute one contract `Row` across independent `World(N)` and `World(2N)` fixtures.
pub fn run_row(row: &Row) {
    assert_no_egress_netns_if_caged().expect("no-egress netns verification failed");
    let (cfg, trusted_tmp) = (TestConfig::current(), layr_objects::fsutil::path_has_trusted_ctime(&std::env::temp_dir()));
    if cfg.tmpfs_lane {
        assert!(!trusted_tmp, "ci-tmpfs requires untrusted-ctime TMPDIR, got {}", std::env::temp_dir().display());
        if row.requires != Requires::UntrustedCtime {
            return;
        }
    } else if cfg.node_lane {
        assert!(std::env::var_os("LAYR_NODE_SOCKET").is_some(), "ci-node requires LAYR_NODE_SOCKET");
        if row.requires != Requires::LinuxNodeRoot {
            return;
        }
    } else {
        match row.requires {
            Requires::TrustedCtime => assert!(trusted_tmp, "contract `{}` requires trusted-ctime TMPDIR", row.name),
            Requires::UntrustedCtime if trusted_tmp => return,
            Requires::Fuse if !Backend::Fuse.is_available() => {
                assert!(!cfg.requires_backend(Backend::Fuse), "ci-fuse requires FUSE for `{}`", row.name);
                return;
            }
            Requires::LinuxOnly if !cfg!(target_os = "linux") => return,
            Requires::LinuxNodeRoot if std::env::var_os("LAYR_NODE_SOCKET").is_none() => return,
            _ => {}
        }
    }

    let subreaper = SubreaperGuard::arm();
    let (n1, n2) = row.custom_sizes.unwrap_or((WORLD_N, WORLD_2N));
    assert!(n1 > 0 && n2 > n1, "contract `{}` must scale strictly (n1={n1}, n2={n2})", row.name);
    let backend = if row.requires == Requires::Fuse { Backend::Fuse } else { Backend::Plain };
    let mut w1 = World::build(&format!("c-{}-n", row.name), n1, row.init_repo, backend).unwrap();
    let mut w2 = World::build(&format!("c-{}-2n", row.name), n2, row.init_repo, backend).unwrap();
    let cow_fs = layr_objects::reflink::supports_reflink(w1.home());
    let (s1, s2) = ((row.scene)(&mut w1).unwrap(), (row.scene)(&mut w2).unwrap());
    if std::env::var_os("LAYR_DUMP_COST").is_some() {
        dump_shot(row.name, "N", &s1);
        dump_shot(row.name, "2N", &s2);
    }
    let mut errors = Vec::new();
    validate_shot(row, &s1, n1, false, cow_fs, &mut errors);
    validate_shot(row, &s2, n2, true, cow_fs, &mut errors);
    drop((w1, w2));
    let leaked = subreaper.reap_orphans();
    if leaked > 0 {
        errors.push(format!("leaked {leaked} live orphaned descendant process(es)"));
    }
    assert!(errors.is_empty(), "contract `{}` (leaf {:?}) failed:\n  - {}", row.name, row.leaf.path(), errors.join("\n  - "));
}

// =============================================================================
// Compile-Time Totality: Every Leaf (101) and Every NetOp (30) MUST Have a Row!
// =============================================================================

const ALL_TABLES: &[&[Row]] = &[vcs::ROWS, fs_pillar::ROWS, caches::ROWS, workflows::ROWS, network::ROWS, surface::ROWS];

const _: () = {
    let mut a = 0;
    while a < Leaf::COUNT {
        let mut b = a + 1;
        while b < Leaf::COUNT {
            assert!(Leaf::ALL[a].hash() != Leaf::ALL[b].hash(), "FNV-1a hash collision between two Leaf paths");
            b += 1;
        }
        a += 1;
    }
    let (mut seen_leaf, mut seen_op, mut t) = ([false; Leaf::COUNT], [false; NetOp::COUNT], 0);
    while t < ALL_TABLES.len() {
        let mut r = 0;
        while r < ALL_TABLES[t].len() {
            seen_leaf[ALL_TABLES[t][r].leaf as usize] = true;
            let mut o = 0;
            while o < ALL_TABLES[t][r].ops.len() {
                seen_op[ALL_TABLES[t][r].ops[o].op() as usize] = true;
                o += 1;
            }
            r += 1;
        }
        t += 1;
    }
    let mut i = 0;
    while i < Leaf::COUNT {
        assert!(seen_leaf[i], "missing contract Row for a Leaf variant — every CLI leaf MUST have a contract");
        i += 1;
    }
    let mut j = 0;
    while j < NetOp::COUNT {
        assert!(seen_op[j], "missing contract Row for a NetOp variant — every NetOp MUST have a contract");
        j += 1;
    }
};

#[test]
fn every_budgeted_cost_meter_is_covered_in_contract_tables() {
    let mut seen = [false; Cost::COUNT];
    seen[Cost::LayrProcs as usize] = true;
    for row in ALL_TABLES.iter().flat_map(|t| t.iter()) {
        for cell in [row.cli, row.host, row.node, row.cc, row.peer].into_iter().flatten() {
            seen[cell.cost() as usize] = true;
        }
    }
    let missing: Vec<_> = Cost::ALL.iter().filter(|c| layr_testkit::cost::is_budgeted(**c) && !seen[**c as usize]).collect();
    assert!(missing.is_empty(), "budgeted Cost meters never declared in any contract Row: {missing:?}");
}
