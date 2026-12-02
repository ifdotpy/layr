//! The cache-adapter hook of core (issue #167). Core stores the overlay property `prune` and runs the
//! adapter that the binary registered under that name. Core names no adapter: `register` gets them
//! from `main`.
//!
//! An adapter runs in a worker process: the layr binary started as `__cache-hook`, as the line owner.
//! The worker is a process group of its own, and the adapter's processes (cargo, pnpm) stay in it.
//! Two limits:
//! - The soft limit (`HOOK_LIMIT`, 120 s) is the adapter's own deadline. The adapter stops its processes
//!   at it, restores or skips the folder, and reports. This is the normal path.
//! - The hard limit is the soft limit plus `GRACE` (10 s). At the hard limit the parent kills the whole
//!   process group. Then a recovery worker runs `recover` on the folder (pnpm puts its copy back). If that
//!   fails, the folder is reported damaged (`Outcome::uncertain`), and the caller marks it so that
//!   saves skip it until a repair of it succeeds.
//!
//! The result is a typed outcome (`Done::outcome`) with one log line; the caller decides what fails.

use crate::privs;
use layr_adapter::{
    gate, observe, process::kill_group, resolve, transaction, CacheAdapter, Cause, Host, Import, Op, Outcome, Probe, Problem,
    Relocated as Counts, Restore, ToolVersion, Tools,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

/// The soft limit of one hook: the adapter stops its processes at it and skips or restores the folder.
pub const HOOK_LIMIT: Duration = Duration::from_secs(120);
/// The soft limit of one build of the standard commands (`warm`): a build of a large project on a loaded machine
/// takes long, and no one waits for the background pass. A build stopped at the limit keeps the units it finished;
/// the next pass goes on from them.
pub const WARM_LIMIT: Duration = Duration::from_secs(120 * 60);
/// The hard limit is the soft limit plus this grace: the parent kills the worker's process group then.
const GRACE: Duration = Duration::from_secs(10);
/// The time limit of a recovery worker (it only restores a copy), and the time the parent waits for it.
const RECOVER_LIMIT: Duration = Duration::from_secs(30);
/// The time limit of a relocation worker (it reads dep-info files and removes fingerprints).
const RELOCATE_LIMIT: Duration = Duration::from_secs(60);
/// The time limit of a toolchain command (`owner_output`): a toolchain manager may install a toolchain first.
const OUTPUT_LIMIT: Duration = Duration::from_secs(60);
/// The argument that starts the worker in the layr binary (`main`).
pub const WORKER_ARG: &str = "__cache-hook";
/// The worker's environment (its parameters): the mode (`warm`, `repair`, `recover` or `relocate`), the setting
/// (`-` for none), the folder, the limit in ms, and for `relocate` the path where the folder is used.
const ENV_MODE: &str = "LAYR_CACHE_HOOK_MODE";
const ENV_SETTING: &str = "LAYR_CACHE_HOOK_SETTING";
const ENV_FOLDER: &str = "LAYR_CACHE_HOOK_FOLDER";
const ENV_LIMIT_MS: &str = "LAYR_CACHE_HOOK_LIMIT_MS";
const ENV_AT: &str = "LAYR_CACHE_HOOK_AT";
const ENV_SCRATCH: &str = "LAYR_CACHE_HOOK_SCRATCH";
/// For `relocate`: the tools that wrote the folder and those of the line that takes it (JSON of a pair of `Tools`).
const ENV_PAIR: &str = "LAYR_CACHE_HOOK_PAIR";
/// The line in the worker's stdout that carries its report, so the parent finds it among other output.
const REPORT_MARK: &str = "LAYR-CACHE-HOOK ";

static ADAPTERS: OnceLock<Vec<Box<dyn CacheAdapter>>> = OnceLock::new();

/// Registers the adapters of the binary. `main` calls it once, before any command runs.
pub fn register(adapters: Vec<Box<dyn CacheAdapter>>) {
    let _ = ADAPTERS.set(adapters);
}

/// The registered adapters.
pub(crate) fn registered() -> &'static [Box<dyn CacheAdapter>] {
    ADAPTERS.get().map(|v| v.as_slice()).unwrap_or(&[])
}

/// What a worker reports: its adapter, and the result of its mode.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct Report {
    pub adapter: String,
    pub result: Payload,
}

/// The result of one worker mode.
#[derive(Serialize, Deserialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Payload {
    Warm(Outcome),
    /// Ok: the folder is whole.
    Repair(Outcome),
    Recover(Result<Restore, String>),
    Relocate(Result<Counts, Problem>),
}

/// The result of one hook run (a build or a repair): its log line, the adapter, and the outcome. A repair that
/// succeeded is `Done`; one that did not is `Failed` with an uncertain folder.
pub struct Done {
    pub log: String,
    pub adapter: Option<String>,
    pub outcome: Outcome,
}

/// Whether a cache may be exposed after relocation. Failure, timeout and a gate that refused require a cold cache.
#[derive(Debug, PartialEq, Eq)]
pub enum Relocation {
    Reused { changed: bool },
    Cold(Problem),
}

pub struct Relocated {
    pub log: String,
    pub outcome: Relocation,
}

/// The command that starts a worker: the layr binary with `__cache-hook`, or the test binary in tests.
pub struct Launch {
    pub exe: PathBuf,
    pub args: Vec<String>,
}

impl Launch {
    /// This layr binary as the worker.
    fn worker() -> Launch {
        Launch { exe: std::env::current_exe().unwrap_or_else(|_| "layr".into()), args: vec![WORKER_ARG.into()] }
    }
}

/// What an adapter gets from the worker: its commands run in the worker's group, and the time limit.
struct WorkerHost {
    until: Instant,
    /// The scratch folder of core (`run_mode`), from the worker's environment.
    scratch: Option<PathBuf>,
}

impl WorkerHost {
    fn new(limit: Duration) -> WorkerHost {
        WorkerHost { until: Instant::now() + limit, scratch: std::env::var_os(ENV_SCRATCH).map(PathBuf::from) }
    }
}

impl Host for WorkerHost {
    fn command(&self, program: &str) -> std::io::Result<Command> {
        // The worker already runs as the owner, with the owner's environment: the child inherits both, and
        // stays in the worker's process group, so a kill of the group stops it too.
        Ok(Command::new(program))
    }

    fn deadline(&self) -> Instant {
        self.until
    }

    fn scratch(&self) -> Option<PathBuf> {
        self.scratch.clone()
    }

    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<bool> {
        #[cfg(target_os = "macos")]
        match crate::sys::apfs_clone(src, dst) {
            Ok(()) => return Ok(true),
            // No clone here (another volume, a file system without clones), and nothing made: the caller copies.
            Err(e)
                if matches!(e.kind(), std::io::ErrorKind::Unsupported | std::io::ErrorKind::CrossesDevices)
                    && dst.symlink_metadata().is_err() => {}
            Err(e) => return Err(e),
        }
        let _ = (src, dst);
        Ok(false)
    }
}

/// The owner's tool directories, then system PATH entries.
pub(crate) fn owner_path_defaults(home: &Path) -> String {
    let directories = registered().iter().flat_map(|adapter| adapter.spec().bin_dirs).map(Path::new);
    let mut paths: Vec<_> = directories.clone().filter(|dir| dir.is_relative()).map(|dir| home.join(dir)).collect();
    paths.push(home.join(".local/bin"));
    paths.extend(directories.filter(|dir| dir.is_absolute()).map(Path::to_path_buf));
    paths.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join(":")
}

/// The request's environment, when the owner of a line (`uid`) asked: its probes and its workers select the tools with it.
pub(crate) fn owner_request(ctx: &crate::ctx::Ctx, uid: u32) -> Option<&HashMap<String, String>> {
    Some(&ctx.env).filter(|_| ctx.caller.uid == uid)
}

/// The environment that selects the tools for owner `uid`, the same for a probe and for the worker that runs the
/// tools: when the owner asked (`own`), each of the selector variables `names` that the request sets, and the request's
/// `PATH` before the defaults.
fn owner_env(uid: u32, own: Option<&HashMap<String, String>>, names: &[&str]) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> =
        own.iter().flat_map(|own| names.iter().filter_map(|&name| Some((name.to_owned(), own.get(name)?.clone())))).collect();
    env.push(("PATH".into(), owner_path(uid, own.and_then(|own| own.get("PATH")).map(String::as_str))));
    env
}

/// The `PATH` of a command of owner `uid`: `own` (the owner's own `PATH`, when the owner asked), then the defaults.
fn owner_path(uid: u32, own: Option<&str>) -> String {
    let home = privs::user(uid).map(|user| user.home).unwrap_or_else(|_| "/".into());
    let defaults = owner_path_defaults(Path::new(&home));
    own.map_or_else(|| defaults.clone(), |own| format!("{own}:{defaults}"))
}

/// Whether a build of any registered adapter writes to `folder` now: one of the lock files that a spec names, in the
/// folder or two levels below it, is held. Every adapter's locks count: a folder's lock tells whatever the folder is
/// called.
pub(crate) fn busy(folder: &Path) -> bool {
    let names: Vec<&str> = registered().iter().flat_map(|adapter| adapter.spec().locks).copied().collect();
    locked(folder, &names)
}

/// Whether one of the lock files `names` is held in `folder` or two levels below it.
fn locked(folder: &Path, names: &[&str]) -> bool {
    let directories = |path: &Path| {
        std::fs::read_dir(path).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()))
    };
    let held = |dir: &Path| {
        names.iter().any(|name| {
            // One open that never waits (a FIFO) and follows no link; only a regular file is a lock.
            use std::os::unix::fs::OpenOptionsExt;
            let flags = libc::O_NONBLOCK | libc::O_NOFOLLOW;
            let open = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(dir.join(name));
            let Ok(file) = open else { return false };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return false;
            }
            match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                    false
                }
                Err(std::fs::TryLockError::WouldBlock) => true,
                Err(std::fs::TryLockError::Error(_)) => false,
            }
        })
    };
    held(folder)
        || directories(folder).any(|entry| {
            let dir = entry.path();
            held(&dir) || directories(&dir).any(|entry| held(&entry.path()))
        })
}

pub(crate) fn import(folder: &Path) -> Import {
    import_adapter(folder).map_or(Import::Other, |(_, kind)| kind)
}

pub(crate) fn import_adapter(folder: &Path) -> Option<(&'static dyn CacheAdapter, Import)> {
    registered().iter().find_map(|adapter| {
        let kind = adapter.spec().import(folder);
        (kind != Import::Other).then_some((adapter.as_ref(), kind))
    })
}

/// The hook's work: a build of the standard commands that also removes what they no longer need (`warm`), or a
/// repair that makes a damaged folder whole (a folder stays marked damaged until it succeeds).
pub use layr_adapter::transaction::Step as Mode;

/// `run` for `mode`.
/// `scratch`: a folder on the store's volume, outside any work tree, for the adapter's temporary copies. `own`: the
/// request, when the owner asked (`owner_request`), for the worker's tool selection (`worker_env`).
pub fn run_mode(
    mode: Mode,
    setting: Option<&str>,
    folder: &Path,
    (uid, own): (u32, Option<&HashMap<String, String>>),
    limit: Duration,
    scratch: &Path,
) -> Done {
    let quiet = |why: &str| Done { log: String::new(), adapter: None, outcome: Outcome::Disabled(why.into()) };
    // Nothing to do, so nothing is started or logged: the hook is off, the owner is root (the hook runs as the
    // owner, and root's folders are never built), or no adapter applies to the folder.
    if setting == Some("none") || uid == 0 {
        return quiet("the hook is off");
    }
    let adapter = match resolve(registered(), setting, folder) {
        Ok(adapter) => adapter,
        // A repair without an adapter is no repair: the folder stays marked damaged.
        Err(reason) if mode == Mode::Repair => {
            let log = format!("{}: not repaired: {reason}; it stays marked damaged", folder.display());
            let outcome = Outcome::failed(Cause::NoRepairAdapter, reason, Restore::NotNeeded);
            return Done { log, adapter: None, outcome };
        }
        Err(reason) if setting.is_some() => {
            let outcome = Outcome::failed(Cause::NotConfigured, reason, Restore::NotNeeded);
            return Done { log: format!("{}: {}", folder.display(), outcome.text(setting)), adapter: None, outcome };
        }
        Err(reason) => return quiet(&reason),
    };
    let mut env = worker_env(adapter, folder, uid, own);
    env.push((ENV_SCRATCH.into(), scratch.display().to_string()));
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    hook_with(mode, &Launch::worker(), &env, Some(adapter.spec().name), folder, uid, limit, limit + GRACE)
}

/// The tool selection of a build or repair worker: the owner's (`owner_env`), then the selectors that the project pins,
/// which the configured commands apply (the first of them may run before the adapter reads the pins itself).
fn worker_env(
    adapter: &dyn CacheAdapter,
    folder: &Path,
    uid: u32,
    own: Option<&HashMap<String, String>>,
) -> Vec<(String, String)> {
    let names: Vec<&str> = adapter.spec().probes.iter().flat_map(|probe| probe.env).copied().collect();
    let mut env = owner_env(uid, own, &names);
    env.extend(adapter.pins(folder).into_iter().filter(|(name, _)| names.contains(&name.as_str())));
    env
}

/// The relocation hook (`CacheAdapter::relocate`) for `folder` of a line of owner `uid`: the folder came from another
/// path, and it is used at `at` from now on; `pair`: the tools that wrote it (its cache state's record) and the tools that
/// the line's probes name (where its key was computed: the line's own checkout). It runs for every owner
/// (root too) and with the hook off (`prune=none`): it only makes stale the outputs that name the old place. An adapter
/// without relocation rows takes the folder as it is (only an explicit portability opt-in reaches it). The log is empty
/// when nothing changed.
pub fn relocate(setting: Option<&str>, folder: &Path, at: &Path, uid: u32, pair: &(Tools, Tools)) -> Relocated {
    let setting = setting.filter(|s| *s != "none");
    match resolve(registered(), setting, folder) {
        Ok(adapter) if adapter.spec().gates.iter().any(|row| row.op == Op::Relocate) => {
            let pair = serde_json::to_string(pair).unwrap_or_default();
            relocate_with(&Launch::worker(), &[(ENV_PAIR, &pair)], Some(adapter.spec().name), folder, at, uid)
        }
        Err(reason) if setting.is_some() => {
            let problem = Problem::new(Cause::RelocationFailed, reason);
            Relocated { log: format!("{}: not relocated: {}", at.display(), problem.detail), outcome: Relocation::Cold(problem) }
        }
        _ => Relocated { log: String::new(), outcome: Relocation::Reused { changed: false } },
    }
}

/// `relocate` with the worker started by `launch` and extra environment for it.
pub fn relocate_with(
    launch: &Launch,
    env: &[(&str, &str)],
    setting: Option<&str>,
    folder: &Path,
    at: &Path,
    uid: u32,
) -> Relocated {
    let at_text = at.display().to_string();
    let mut env = env.to_vec();
    env.push((ENV_AT, &at_text));
    relocation_result(execute(launch, &env, "relocate", setting, folder, uid, RELOCATE_LIMIT, RELOCATE_LIMIT + GRACE), at)
}

fn relocation_result(result: Run, at: &Path) -> Relocated {
    let shown = at.display();
    let cold = |problem: Problem, by: String| Relocated {
        log: format!("{shown}: not relocated{by}: {}", problem.detail),
        outcome: Relocation::Cold(problem),
    };
    let failed = |cause, detail: String| cold(Problem::new(cause, detail), String::new());
    match result {
        Run::Report(Report { result: Payload::Relocate(Ok(counts)), .. }) => {
            let changed = counts.rewritten != 0 || counts.stale != 0;
            let numbers = changed.then(|| format!("units rewritten {}, stale {}", counts.rewritten, counts.stale));
            let lines: Vec<String> = numbers.into_iter().chain(counts.note.clone()).map(|l| format!("{shown}: {l}")).collect();
            Relocated { log: lines.join("\nlayr: relocate "), outcome: Relocation::Reused { changed } }
        }
        Run::Report(Report { adapter, result: Payload::Relocate(Err(problem)) }) => cold(problem, format!(" with {adapter}")),
        Run::Report(_) => failed(Cause::HookFailed, "the cache hook gave another report".into()),
        Run::Start(e) => failed(Cause::HookFailed, format!("cannot start the cache hook: {e}")),
        Run::Failed(e) => failed(Cause::HookFailed, e),
        Run::Killed => failed(Cause::TimedOut, format!("timed out after {} s", RELOCATE_LIMIT.as_secs())),
    }
}

/// `run_mode` with the worker started by `launch`, extra environment for it, and the wait for it. A worker that was
/// stopped at the hard limit, or that ended without a report, may have changed the folder: the adapter's `recover`
/// runs then (cargo has nothing to restore; pnpm puts its copy back), and what it says decides whether the folder is
/// as it was. A worker that never started changed nothing. A repair that did not succeed leaves the folder marked
/// damaged.
#[allow(clippy::too_many_arguments)]
pub fn hook_with(
    mode: Mode,
    launch: &Launch,
    env: &[(&str, &str)],
    setting: Option<&str>,
    folder: &Path,
    uid: u32,
    limit: Duration,
    wait: Duration,
) -> Done {
    let shown = folder.display();
    let warm = mode == Mode::Warm;
    let run = execute(launch, env, if warm { "warm" } else { "repair" }, setting, folder, uid, limit, wait);
    // After a stop or a lost report: whether the adapter put the folder back.
    let recover = || match execute(launch, env, "recover", setting, folder, uid, RECOVER_LIMIT, RECOVER_LIMIT + GRACE) {
        Run::Report(Report { result: Payload::Recover(Ok(restore)), .. }) => (restore, String::new()),
        Run::Report(Report { result: Payload::Recover(Err(reason)), .. }) => (Restore::Uncertain, reason),
        Run::Report(_) => (Restore::Uncertain, "the recovery gave another report".into()),
        Run::Start(e) | Run::Failed(e) => (Restore::Uncertain, e),
        Run::Killed => (Restore::Uncertain, "the recovery timed out".into()),
    };
    let (adapter, outcome) = match run {
        Run::Report(Report { adapter, result: Payload::Warm(outcome) }) if warm => (Some(adapter), outcome),
        Run::Report(Report { adapter, result: Payload::Repair(outcome) }) if !warm => (Some(adapter), outcome),
        // A worker that never started changed nothing, in either mode.
        Run::Start(e) => {
            (None, Outcome::failed(Cause::HookFailed, format!("cannot start the cache hook: {e}"), Restore::NotNeeded))
        }

        other => {
            let (cause, why) = match other {
                Run::Killed => (Cause::TimedOut, format!("timed out after {} s, processes stopped", limit.as_secs())),
                Run::Failed(e) => (Cause::HookFailed, e),
                _ => (Cause::HookFailed, "the cache hook gave another report".to_string()),
            };
            let (restore, more) = if warm { recover() } else { (Restore::Uncertain, String::new()) };
            let detail = if more.is_empty() { why } else { format!("{why}; not restored: {more}") };
            (None, Outcome::failed(cause, detail, restore))
        }
    };
    // Without a report the adapter is still the one this hook started.
    let adapter = adapter.or_else(|| setting.map(str::to_owned));
    let by = adapter.as_ref().map(|a| format!(" with {a}")).unwrap_or_default();
    let log = match (&outcome, warm) {
        (Outcome::Done { .. }, false) => format!("{shown}: repaired{by}"),
        (Outcome::Failed { problem, .. }, false) => {
            format!("{shown}: not repaired{by}: {}; it stays marked damaged", problem.detail)
        }
        (Outcome::Done { .. }, true) => format!("{shown}: built{by}"),
        (outcome, true) if outcome.uncertain() => {
            format!("{shown}: {}; marked damaged, saves skip it until a repair succeeds", outcome.text(adapter.as_deref()))
        }
        (outcome, _) => format!("{shown}: {}", outcome.text(adapter.as_deref())),
    };
    Done { log, adapter, outcome }
}

/// What one worker run ended with.
enum Run {
    /// The worker printed its report.
    Report(Report),
    /// The worker never started (the owner cannot run it): nothing ran, the folder is as it was.
    Start(String),
    /// The worker ended without a report: it may have changed the folder.
    Failed(String),
    /// The worker was still running at the wait: its process group was killed.
    Killed,
}

/// Starts a worker in `mode` on `folder`, and waits `wait` for it. `env` is extra environment for it.
#[allow(clippy::too_many_arguments)]
fn execute(
    launch: &Launch,
    env: &[(&str, &str)],
    mode: &str,
    setting: Option<&str>,
    folder: &Path,
    uid: u32,
    limit: Duration,
    wait: Duration,
) -> Run {
    let mut vars: Vec<(String, String)> = vec![
        (ENV_MODE.into(), mode.into()),
        (ENV_SETTING.into(), setting.unwrap_or("-").into()),
        (ENV_FOLDER.into(), folder.display().to_string()),
        (ENV_LIMIT_MS.into(), limit.as_millis().to_string()),
        ("PATH".into(), owner_path(uid, None)),
    ];
    vars.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let mut cmd = Command::new(&launch.exe);
    crate::sys::inherit_background(&mut cmd);
    cmd.args(&launch.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Err(e) = privs::command_as(&mut cmd, uid, &vars) {
        return Run::Start(format!("{e:#}"));
    }
    // The worker is a group leader: its adapter's processes stay in this group (see `WorkerHost`).
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Run::Start(e.to_string()),
    };
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(wait) {
        Ok(Ok(out)) => {
            let text = String::from_utf8_lossy(&out.stdout);
            match text.lines().find_map(|l| l.strip_prefix(REPORT_MARK)).and_then(|j| serde_json::from_str::<Report>(j).ok()) {
                Some(r) if out.status.success() => Run::Report(r),
                _ => Run::Failed(format!("the cache hook gave no successful report ({})", out.status)),
            }
        }
        Ok(Err(e)) => Run::Failed(e.to_string()),
        Err(_) => {
            kill_group(pid);
            Run::Killed
        }
    }
}

/// The worker and its processes (cargo, pnpm) stop when the layr process that started it goes (a daemon restart, a
/// killed command): nobody waits for them any more, and they must not keep writing a cache folder that the next
/// pass copies or builds. The worker leads its process group, so one kill of the group stops all of them.
fn stop_when_orphaned() {
    let parent = rustix::process::getppid();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        if rustix::process::getppid() != parent {
            kill_group(std::process::id());
            std::process::exit(1);
        }
    });
}

/// The worker (`__cache-hook`): runs the mode and the adapter that its environment names, and prints the
/// report. Exit code 0 when a report was printed.
pub fn worker() -> i32 {
    worker_with(registered())
}

/// The worker with the adapters given (tests use fake adapters).
pub fn worker_with(adapters: &'static [Box<dyn CacheAdapter>]) -> i32 {
    stop_when_orphaned();
    match serde_json::to_string(&work(adapters, &|k| std::env::var(k).unwrap_or_default())) {
        Ok(json) => {
            println!("{REPORT_MARK}{json}");
            0
        }
        Err(_) => 1,
    }
}

/// The worker's report for the parameters that `var` reads (its environment).
fn work(adapters: &[Box<dyn CacheAdapter>], var: &dyn Fn(&str) -> String) -> Report {
    let setting = var(ENV_SETTING);
    let setting = (setting != "-").then_some(setting);
    let folder = PathBuf::from(var(ENV_FOLDER));
    let found = resolve(adapters, setting.as_deref(), &folder);
    let adapter = found.as_ref().map_or_else(|_| setting.clone().unwrap_or("-".into()), |a| a.spec().name.to_string());
    let host = WorkerHost::new(Duration::from_millis(var(ENV_LIMIT_MS).parse().unwrap_or(0)));
    // The tools that the adapter's commands run are the ones that its spec's probes name here. A repair runs the spec's
    // recipe in core's transaction; an adapter without one has nothing to repair (its build makes what is missing
    // again). A relocation runs no process: the gate takes the pair of its parent (`relocate`).
    let result = match (var(ENV_MODE).as_str(), found) {
        ("relocate", Ok(found)) => {
            let (writer, reader): (Tools, Tools) = serde_json::from_str(&var(ENV_PAIR)).unwrap_or_default();
            let at = PathBuf::from(var(ENV_AT));
            Payload::Relocate(gate(found.spec(), Op::Relocate, &writer, &reader).and_then(|p| found.relocate(&p, &folder, &at)))
        }
        ("relocate", Err(reason)) => Payload::Relocate(Err(Problem::new(Cause::RelocationFailed, reason))),
        ("recover", found) => Payload::Recover(found.and_then(|found| transaction::recover(&host, found.spec(), &folder))),
        ("warm", Ok(found)) => Payload::Warm(found.warm(&host, &folder, &observe(&host, found, &folder))),
        ("warm", Err(reason)) => Payload::Warm(Outcome::failed(Cause::NotConfigured, reason, Restore::NotNeeded)),
        (_, Ok(found)) if found.spec().recipe.is_none() => Payload::Repair(Outcome::Done { freed: 0 }),
        (_, Ok(found)) => Payload::Repair(transaction::run(&host, found.spec(), &folder, Mode::Repair, &Tools::new())),
        (_, Err(reason)) => Payload::Repair(Outcome::failed(Cause::NoRepairAdapter, reason, Restore::NotNeeded)),
    };
    Report { adapter, result }
}

/// The adapter of `folder` for its cache key: the one that the overlay property `prune` names, or the one that
/// detects the folder (also when the property turns the prune off or names no known adapter): the key does not
/// depend on the prune setting.
pub fn adapter_for(setting: Option<&str>, folder: &Path) -> Option<&'static dyn CacheAdapter> {
    resolve(registered(), setting.filter(|s| *s != "none"), folder).or_else(|_| resolve(registered(), None, folder)).ok()
}

/// Inputs that can select another executable in the same request: the memo key of a probe's output.
#[derive(Clone, Eq, PartialEq)]
struct ProbeKey {
    program: &'static str,
    args: &'static [&'static str],
    dir: PathBuf,
    uid: u32,
    env: Vec<(String, String)>,
}

thread_local! {
    static OUTPUTS: std::cell::RefCell<Vec<(ProbeKey, Option<String>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn clear_toolchain_probes() {
    OUTPUTS.with(|outputs| outputs.borrow_mut().clear());
}

/// The output of each of `probes` (None: no output), memoised per request. `pins`: the values that the project pins
/// for their selector variables. Probe from the real checkout so directory overrides and ancestor config apply. A
/// check may call its checkout something else inside the sandbox, but the host probe needs a directory the owner can
/// enter. The probes that are not memoised yet run at once, in parallel.
pub fn toolchain_outputs(
    ctx: &crate::ctx::Ctx,
    probes: &[Probe],
    dir: &Path,
    uid: u32,
    pins: &[(String, String)],
) -> Vec<Option<String>> {
    let own = owner_request(ctx, uid);
    let probe = |t: &Probe| {
        // A selector (or `PATH`) that the project pins and the owner's request does not set the same way leaves the tool
        // unknown: only the configured builds apply the pins, a plain build in the owner's shell does not (another
        // caller's request sets none).
        let differs = |name: &str| {
            pins.iter().rfind(|(key, _)| key == name).is_some_and(|(_, pin)| own.and_then(|own| own.get(name)) != Some(pin))
        };
        if t.env.iter().copied().chain(["PATH"]).any(differs) {
            return None;
        }
        let env = owner_env(uid, own, t.env);
        Some(ProbeKey { program: t.program, args: t.args, dir: dir.to_path_buf(), uid, env })
    };
    let ids: Vec<_> = probes.iter().map(probe).collect();
    let known = |id: &ProbeKey| OUTPUTS.with(|outputs| outputs.borrow().iter().any(|(key, _)| key == id));
    let mut new: Vec<&ProbeKey> = Vec::new();
    for id in ids.iter().flatten() {
        if !known(id) && !new.contains(&id) {
            new.push(id);
        }
    }
    // The first runs here, the others on their own threads meanwhile.
    let outs: Vec<_> = std::thread::scope(|s| {
        let others: Vec<_> = new.iter().skip(1).map(|&id| s.spawn(|| run_probe(id))).collect();
        let first = new.first().map(|id| run_probe(id));
        first.into_iter().chain(others.into_iter().map(|run| run.join().ok().flatten())).collect()
    });
    OUTPUTS.with(|outputs| {
        let mut outputs = outputs.borrow_mut();
        outputs.extend(new.into_iter().cloned().zip(outs));
        ids.iter().map(|id| id.as_ref().and_then(|id| outputs.iter().find(|(key, _)| key == id)?.1.clone())).collect()
    })
}

/// The tools that `adapter`'s probes name for `folder` of a line of owner `uid` (`toolchain_outputs`, memoised).
pub fn reader_tools(ctx: &crate::ctx::Ctx, adapter: &dyn CacheAdapter, folder: &Path, uid: u32) -> Tools {
    let probes = adapter.spec().probes;
    tools_of(probes, &toolchain_outputs(ctx, probes, folder.parent().unwrap_or(folder), uid, &adapter.pins(folder)))
}

/// The tools that the outputs of `probes` name (`toolchain_outputs`).
pub fn tools_of(probes: &[Probe], outputs: &[Option<String>]) -> Tools {
    let named = probes
        .iter()
        .zip(outputs)
        .filter_map(|(p, out)| Some((p.program.to_owned(), ToolVersion::of(p.program, out.as_ref()?)?)));
    named.collect()
}

fn run_probe(id: &ProbeKey) -> Option<String> {
    let mut cmd = Command::new(id.program);
    cmd.args(id.args).current_dir(&id.dir);
    privs::command_as(&mut cmd, id.uid, &id.env).ok()?;
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let out = layr_adapter::process::run(&mut cmd, Some(Instant::now() + OUTPUT_LIMIT)).ok()?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_adapter::Spec;
    use std::path::PathBuf;

    /// Fake adapters. `ok` builds, `fail` fails its build, `slow` sleeps past the limit, `slow-writes` sleeps past
    /// the limit and then writes a file. `hard-restore` makes the copy of core's transaction, damages the folder and
    /// sleeps past the limit: the recovery puts the copy back. `hard-stuck` does the same in a folder that its recipe
    /// does not name: it cannot recover nor repair. `lost` ends without a report after it changed the folder.
    struct Fake(&'static Spec);

    /// A fake's spec: a recipe (`transaction::recover`) for the folder of `folder(name)`, unless `hard-stuck`.
    fn fake(name: &'static str) -> Box<dyn CacheAdapter> {
        let recipe = matches!(name, "hard-restore" | "hard-stuck" | "lost").then_some(layr_adapter::Recipe {
            program: "true",
            check: None,
            check_refused: Cause::BuildFailed,
            warm: &[],
            repair: &[],
            protect: &["inputs.txt"],
            env: &[],
            refuse_beside: &[],
            inputs: &[],
        });
        Box::new(Fake(Box::leak(Box::new(Spec {
            name,
            folder: if name == "hard-stuck" { "elsewhere" } else { name },
            beside: "none",
            unless_beside: &[],
            import_beside: "none",
            bin_dirs: &[],
            locks: &[],
            portable: true,
            key_env: &[],
            key_env_like: |_| false,
            probes: &[],
            gates: &[layr_adapter::Gate { op: Op::Relocate, program: "fake", from: [1, 0, 0], until: None, except: &[] }],
            recipe,
        }))))
    }

    /// The copy that core's transaction makes of `folder` (no scratch folder).
    fn copy_of(folder: &Path) -> PathBuf {
        folder.with_file_name(format!("{}.layr-prune", folder.file_name().unwrap().to_string_lossy()))
    }

    impl CacheAdapter for Fake {
        fn spec(&self) -> &'static Spec {
            self.0
        }
        fn relocate(&self, _permit: &layr_adapter::Permit, _folder: &Path, _at: &Path) -> Result<Counts, Problem> {
            match self.0.name {
                "fail" => Err(Problem::new(Cause::RelocationFailed, "relocation failed")),
                "slow" => {
                    std::thread::sleep(Duration::from_secs(3));
                    Ok(Counts::default())
                }
                _ => Ok(Counts { rewritten: 2, stale: 1, note: None }),
            }
        }
        fn warm(&self, _host: &dyn Host, folder: &Path, _tools: &Tools) -> Outcome {
            let built = |r: std::io::Result<()>| match r {
                Ok(()) => Outcome::Done { freed: 0 },
                Err(e) => Outcome::failed(Cause::BuildFailed, e.to_string(), Restore::NotNeeded),
            };
            let damage = |folder: &Path| {
                let copy = copy_of(folder);
                let _ = std::fs::create_dir(&copy);
                let _ = std::fs::write(copy.join("kept.txt"), "before");
                let _ = std::fs::remove_file(folder.join("kept.txt"));
                let _ = std::fs::write(folder.join("partial.txt"), "half");
            };
            match self.0.name {
                "ok" => built(std::fs::write(folder.join("built.txt"), "built")),
                "slow" => {
                    std::thread::sleep(Duration::from_secs(3));
                    Outcome::Done { freed: 0 }
                }
                "slow-writes" => {
                    std::thread::sleep(Duration::from_secs(3));
                    built(std::fs::write(folder.join("late.txt"), "written after the limit"))
                }
                "hard-restore" | "hard-stuck" => {
                    damage(folder);
                    std::thread::sleep(Duration::from_secs(3));
                    Outcome::Done { freed: 0 }
                }
                // The worker ends without a report after it changed the folder.
                "lost" => {
                    damage(folder);
                    std::process::exit(3)
                }
                _ => Outcome::failed(Cause::BuildFailed, "no build", Restore::NotNeeded),
            }
        }
    }

    /// The worker's report for `mode` with `setting` on an unused folder, in this process.
    fn run_adapter(adapters: &[Box<dyn CacheAdapter>], setting: Option<&str>, mode: &str) -> Payload {
        let var = |k: &str| match k {
            ENV_MODE => mode.to_owned(),
            ENV_SETTING => setting.unwrap_or("-").to_owned(),
            ENV_FOLDER => "unused".to_owned(),
            ENV_LIMIT_MS => HOOK_LIMIT.as_millis().to_string(),
            _ => String::new(),
        };
        work(adapters, &var).result
    }

    fn fakes() -> &'static [Box<dyn CacheAdapter>] {
        let names = ["ok", "fail", "slow", "slow-writes", "hard-restore", "hard-stuck", "lost"];
        Box::leak(Box::new(names.map(fake).into_iter().collect::<Vec<_>>()))
    }

    /// The test binary as the worker: the test `worker_entry` runs the worker when the test env is set.
    fn launch() -> Launch {
        Launch {
            exe: std::env::current_exe().unwrap(),
            args: vec!["--exact".into(), "cache_hook::tests::worker_entry".into(), "--nocapture".into()],
        }
    }

    const TEST_ENV: [(&str, &str); 1] = [("LAYR_CACHE_HOOK_TEST", "1")];

    /// A fresh folder with one file, under the temp dir.
    fn folder(name: &str) -> PathBuf {
        // The name alone, in a project folder of its own (a recovery locks it) in a folder of this process: the worker
        // (another process) names the same folder in its spec.
        let base = std::env::temp_dir().canonicalize().unwrap().join(format!("layr-cache-hook-{}", std::process::id()));
        let dir = base.join(name).join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kept.txt"), "before").unwrap();
        dir
    }

    fn me() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[test]
    fn toolchain_probes_use_the_checkout_and_effective_selector() -> anyhow::Result<()> {
        let root = crate::repo::Temp::plain(folder("toolchain-probe"));
        let first = root.path.join("first");
        let second = root.path.join("second");
        std::fs::create_dir(&first)?;
        std::fs::create_dir(&second)?;
        let ctx = crate::ctx::Ctx {
            store: crate::store::Store::open(&root.path.join("store"))?,
            caller: crate::ctx::Caller::from_uid(me()),
            cwd: root.path.clone(),
            env: [("FIXTURE_TOOLCHAIN".into(), "shell".into())].into(),
            out: std::cell::RefCell::new(Box::new(std::io::sink())),
            author: Default::default(),
            captures: Default::default(),
        };
        let tool = Probe {
            program: "/bin/sh",
            args: &["-c", "printf '%s|%s' \"$PWD\" \"$FIXTURE_TOOLCHAIN\""],
            env: &["FIXTURE_TOOLCHAIN"],
            key: true,
        };
        let output = |dir: &Path, pins: &[(String, String)]| {
            toolchain_outputs(&ctx, std::slice::from_ref(&tool), dir, me(), pins).remove(0)
        };
        assert_eq!(output(&first, &[]), Some(format!("{}|shell", first.display())));
        assert_eq!(output(&second, &[]), Some(format!("{}|shell", second.display())));
        // A pin that the owner's shell does not use: a plain build may have run another tool. One that it uses counts.
        assert_eq!(output(&first, &[("FIXTURE_TOOLCHAIN".into(), "workspace".into())]), None);
        let pins = [("FIXTURE_TOOLCHAIN".into(), "shell".into())];
        assert_eq!(output(&first, &pins), Some(format!("{}|shell", first.display())));
        let another = if me() == 0 { 1 } else { 0 };
        assert_eq!(toolchain_outputs(&ctx, std::slice::from_ref(&tool), &first, another, &pins), [None]);
        // The worker that runs the tools gets the selection that the probe saw (`run_mode`), and another caller's none.
        let selector = |own| owner_env(me(), own, tool.env).into_iter().find(|(name, _)| name != "PATH");
        assert_eq!(selector(owner_request(&ctx, me())), Some(("FIXTURE_TOOLCHAIN".into(), "shell".into())));
        assert_eq!(selector(owner_request(&ctx, another)), None);
        // A pinned `PATH` that the owner's shell does not use: a plain build may have run another tool.
        let path = [("PATH".into(), "/pinned".into())];
        assert_eq!(toolchain_outputs(&ctx, std::slice::from_ref(&tool), &first, me(), &path), [None]);
        // The configured build worker applies the project's pin over the owner's selection (its probe does not).
        let adapters = layr_cache::adapters();
        let cargo =
            adapters.iter().find(|adapter| adapter.spec().name == "cargo").ok_or_else(|| anyhow::anyhow!("no cargo adapter"))?;
        let manifest = "[workspace.metadata.layr-retest.env]\nRUSTUP_TOOLCHAIN = \"1.100.0\"\n";
        std::fs::write(first.join("Cargo.toml"), manifest)?;
        let own: HashMap<String, String> =
            [("RUSTUP_TOOLCHAIN".into(), "1.80.0".into()), ("RUSTUP_HOME".into(), "/toolchains".into())].into();
        let worker = worker_env(cargo.as_ref(), &first.join("target"), me(), Some(&own));
        let selected = worker.iter().rfind(|(name, _)| name == "RUSTUP_TOOLCHAIN").map(|(_, value)| value.as_str());
        assert_eq!(selected, Some("1.100.0"));
        assert!(worker.iter().any(|(name, value)| name == "RUSTUP_HOME" && value == "/toolchains"));
        assert!(cargo.spec().probes.iter().all(|probe| probe.env.contains(&"RUSTUP_HOME")));
        // A merge that lands changes may change the tools: the memo is gone.
        let file = Probe { program: "/bin/cat", args: &["selected"], env: &[], key: true };
        let read = || toolchain_outputs(&ctx, std::slice::from_ref(&file), &first, me(), &[]).remove(0);
        std::fs::write(first.join("selected"), "old")?;
        assert_eq!(read().as_deref(), Some("old"));
        std::fs::write(first.join("selected"), "new")?;
        assert_eq!(read().as_deref(), Some("old"), "memoised in one request");
        crate::cache_overlay::landed("line", &[]);
        assert_eq!(read().as_deref(), Some("new"));
        Ok(())
    }

    #[test]
    fn toolchain_probes_keep_their_order_and_run_each_command_once() -> anyhow::Result<()> {
        let root = crate::repo::Temp::plain(folder("toolchain-once"));
        let ctx = crate::ctx::Ctx {
            store: crate::store::Store::open(&root.path.join("store"))?,
            caller: crate::ctx::Caller::from_uid(me()),
            cwd: root.path.clone(),
            env: Default::default(),
            out: std::cell::RefCell::new(Box::new(std::io::sink())),
            author: Default::default(),
            captures: Default::default(),
        };
        let tool = |args: &'static [&'static str]| Probe { program: "/bin/sh", args, env: &[], key: true };
        let (a, b) = (tool(&["-c", "echo a >> runs; printf a"]), tool(&["-c", "echo b >> runs; printf b"]));
        let none = tool(&["-c", "echo none >> runs; exit 1"]);
        let outputs = |tools: &[Probe]| toolchain_outputs(&ctx, tools, &root.path, me(), &[]);
        assert_eq!(outputs(&[a, none, tool(&["-c", "echo a >> runs; printf a"])]), [Some("a".into()), None, Some("a".into())]);
        assert_eq!(outputs(&[b, tool(&["-c", "echo none >> runs; exit 1"])]), [Some("b".into()), None]);
        let mut runs: Vec<_> = std::fs::read_to_string(root.path.join("runs"))?.lines().map(str::to_owned).collect();
        runs.sort();
        assert_eq!(runs, ["a", "b", "none"], "each command ran once, a failure too");
        Ok(())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// The worker, started with the fake adapters. The test env makes it run; otherwise it is a no-op test.
    #[test]
    fn worker_entry() {
        if std::env::var_os("LAYR_CACHE_HOOK_TEST").is_none() {
            return;
        }
        std::process::exit(worker_with(fakes()));
    }

    fn hook(setting: &str, dir: &Path, uid: u32, limit_ms: u64, wait_ms: u64) -> Done {
        hook_with(
            Mode::Warm,
            &launch(),
            &TEST_ENV,
            Some(setting),
            dir,
            uid,
            Duration::from_millis(limit_ms),
            Duration::from_millis(wait_ms),
        )
    }

    #[test]
    fn relocation_reports_whether_output_changed() {
        for (rewritten, stale, note, log) in [
            (0, 0, None, ""),
            (3, 0, None, "/target: units rewritten 3, stale 0"),
            (0, 2, None, "/target: units rewritten 0, stale 2"),
            (3, 2, None, "/target: units rewritten 3, stale 2"),
            (0, 0, Some("built elsewhere"), "/target: built elsewhere"),
            (1, 0, Some("built elsewhere"), "/target: units rewritten 1, stale 0\nlayr: relocate /target: built elsewhere"),
        ] {
            let note = note.map(String::from);
            let report = Report { adapter: "cargo".into(), result: Payload::Relocate(Ok(Counts { rewritten, stale, note })) };
            let done = relocation_result(Run::Report(report), Path::new("/target"));
            assert_eq!(done.outcome, Relocation::Reused { changed: rewritten + stale != 0 });
            assert_eq!(done.log, log);
        }
    }

    #[test]
    fn relocation_rejects_adapter_errors_missing_workers_and_timeouts() {
        let dir = folder("relocation");
        // The fakes probe nothing: a writer of the tested version is no pair; their gate refuses.
        // A tested writer and reader relocate; an unknown reader refuses.
        let env = [TEST_ENV[0], (ENV_PAIR, r#"[{"fake":"1.0.0"},{"fake":"1.0.0"}]"#)];
        let done = relocate_with(&launch(), &env, Some("ok"), &dir, &dir, me());
        assert_eq!(done.outcome, Relocation::Reused { changed: true }, "{}", done.log);
        let env = [TEST_ENV[0], (ENV_PAIR, r#"[{"fake":"1.0.0"},{}]"#)];
        let done = relocate_with(&launch(), &env, Some("ok"), &dir, &dir, me());
        assert!(matches!(&done.outcome, Relocation::Cold(p) if p.cause == Cause::GateReaderUnknown), "{}", done.log);
        let cold = |done: Relocated| match done.outcome {
            Relocation::Cold(problem) => Some(problem.cause),
            Relocation::Reused { .. } => None,
        };
        let missing = Launch { exe: "/nonexistent/layr-worker".into(), args: vec![] };
        assert_eq!(cold(relocate_with(&missing, &[], None, &dir, &dir, me())), Some(Cause::HookFailed));
        let run = execute(
            &launch(),
            &TEST_ENV,
            "relocate",
            Some("slow"),
            &dir,
            me(),
            Duration::from_millis(100),
            Duration::from_millis(300),
        );
        let done = relocation_result(run, &dir);
        assert!(
            done.log.contains("timed out") || done.log.contains("reader-unknown") || done.log.contains("unknown"),
            "{}",
            done.log
        );
        assert!(matches!(done.outcome, Relocation::Cold(_)));
        assert_eq!(cold(relocation_result(Run::Failed("no report".into()), &dir)), Some(Cause::HookFailed));
        let report = Report {
            adapter: "fail".into(),
            result: Payload::Relocate(Err(Problem::new(Cause::RelocationFailed, "relocation failed"))),
        };
        let done = relocation_result(Run::Report(report), &dir);
        assert!(done.log.contains("not relocated with fail: relocation failed"), "{}", done.log);
    }

    #[test]
    fn warm_builds_in_the_worker_and_names_a_failed_build() {
        let dir = folder("warm");
        let ms = Duration::from_millis;
        let done = hook_with(Mode::Warm, &launch(), &TEST_ENV, Some("ok"), &dir, me(), ms(5000), ms(20000));
        assert!(done.log.contains("built with ok") && done.outcome.built(), "{}", done.log);
        assert!(dir.join("built.txt").exists());
        let done = hook_with(Mode::Warm, &launch(), &TEST_ENV, Some("fail"), &dir, me(), ms(5000), ms(20000));
        assert!(
            done.log.contains("not built with fail: no build") && !done.outcome.built() && !done.outcome.uncertain(),
            "{}",
            done.log
        );
    }

    #[test]
    fn a_repair_clears_the_damage_only_when_the_adapter_repaired_the_folder() {
        let dir = folder("repair");
        let ms = Duration::from_millis;
        // Without a recipe there is nothing to repair: a build makes what is missing again.
        let done = hook_with(Mode::Repair, &launch(), &TEST_ENV, Some("ok"), &dir, me(), ms(5000), ms(20000));
        assert!(!done.outcome.uncertain() && done.log.contains("repaired with ok"), "{}", done.log);
        // A recipe that cannot run on the folder repairs nothing: the mark stays.
        let done = hook_with(Mode::Repair, &launch(), &TEST_ENV, Some("hard-stuck"), &dir, me(), ms(5000), ms(20000));
        assert!(!done.outcome.built() && done.log.contains("stays marked damaged"), "{}", done.log);
    }

    #[test]
    fn missing_adapters_produce_mode_specific_reports() {
        let warm = |setting: Option<&str>| run_adapter(&[], setting, "warm");
        assert!(matches!(warm(Some("missing")), Payload::Warm(Outcome::Failed { restore: Restore::NotNeeded, .. })));
        assert!(matches!(warm(None), Payload::Warm(Outcome::Failed { restore: Restore::NotNeeded, .. })));
        // A repair without an adapter is no repair: the folder stays marked damaged.
        let repair = run_adapter(&[], Some("missing"), "repair");
        assert!(matches!(
            repair,
            Payload::Repair(Outcome::Failed { problem: Problem { cause: Cause::NoRepairAdapter, .. }, .. })
        ));
    }

    #[test]
    fn failed_adapter_actions_report_whether_the_folder_is_whole() {
        let adapters = [fake("fail"), fake("hard-stuck")];
        let warm = run_adapter(&adapters, Some("fail"), "warm");
        assert!(matches!(warm, Payload::Warm(Outcome::Failed { restore: Restore::NotNeeded, .. })), "{warm:?}");
        let repair = run_adapter(&adapters, Some("hard-stuck"), "repair");
        assert!(matches!(repair, Payload::Repair(Outcome::Failed { .. })), "{repair:?}");
    }

    /// A worker that ends without a report may have changed the folder: the recovery runs, and the folder is whole
    /// only when it put its copy back.
    #[test]
    fn a_lost_report_runs_the_recovery() {
        let dir = folder("lost");
        let ms = Duration::from_millis;
        let done = hook_with(Mode::Warm, &launch(), &TEST_ENV, Some("lost"), &dir, me(), ms(5000), ms(20000));
        // The copy is back; the interrupted step may have written a protected file: a repair installs again.
        assert!(done.outcome.uncertain(), "{}", done.log);
        assert_eq!(done.adapter.as_deref(), Some("lost"), "the adapter it started is named without a report");
        assert_eq!(names(&dir), vec!["kept.txt".to_string()]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_worker_clones_a_whole_tree_in_one_step_on_apfs() {
        let src = folder("tree");
        std::fs::create_dir_all(src.join("pkg/lib")).unwrap();
        std::fs::write(src.join("pkg/lib/index.js"), "whole").unwrap();
        let dst = src.with_file_name(format!("{}-copy", src.file_name().unwrap().to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dst);
        let host = WorkerHost { until: Instant::now() + Duration::from_secs(5), scratch: None };
        assert!(host.clone_tree(&src, &dst).unwrap());
        assert_eq!(std::fs::read_to_string(dst.join("pkg/lib/index.js")).unwrap(), "whole");
        assert_eq!(names(&dst), names(&src));
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn none_keeps_the_folder_and_an_unknown_name_is_logged() {
        let dir = folder("none");
        let warm = |setting| run_mode(Mode::Warm, Some(setting), &dir, (1, None), Duration::from_secs(5), &dir);
        assert!(warm("none").log.is_empty());
        assert!(warm("maven").log.contains("unknown prune adapter 'maven'"));
        assert_eq!(names(&dir), vec!["kept.txt".to_string()]);
    }

    /// Checked at the production entry, and silent: the root owner's folders are never built, whatever user runs
    /// the tests.
    #[test]
    fn the_root_owner_is_never_built() {
        let dir = folder("root");
        let done = run_mode(Mode::Warm, Some("ok"), &dir, (0, None), Duration::from_secs(5), &dir);
        assert!(done.log.is_empty() && matches!(done.outcome, Outcome::Disabled(_)));
        assert_eq!(names(&dir), vec!["kept.txt".to_string()]);
    }

    /// A lock that a build holds in the folder or two levels below (a cross-target profile) makes it busy; a lock file
    /// that nobody holds, a link and a FIFO do not.
    #[test]
    fn a_held_lock_two_levels_down_is_a_writer() -> std::io::Result<()> {
        let dir = folder("locks");
        std::fs::create_dir_all(dir.join("host/release"))?;
        let lock = std::fs::File::options().read(true).write(true).create_new(true).open(dir.join("host/release/build.lock"))?;
        assert!(!locked(&dir, &["build.lock"]), "a lock file that nobody holds");
        lock.lock()?;
        assert!(locked(&dir, &["build.lock"]) && !locked(&dir, &["other.lock"]));
        lock.unlock()?;
        std::os::unix::fs::symlink(dir.join("host/release/build.lock"), dir.join("build.lock"))?;
        lock.lock()?;
        assert!(locked(&dir.join("host"), &["build.lock"]), "one level down");
        std::fs::remove_dir_all(dir.join("host"))?;
        assert!(!locked(&dir, &["build.lock"]), "a link is no lock");
        Ok(())
    }

    /// A folder that no adapter applies to is left alone, silently, without starting a worker.
    #[test]
    fn a_folder_without_an_adapter_is_silent() {
        let dir = folder("silent");
        let done = run_mode(Mode::Warm, None, &dir, (me(), None), Duration::from_secs(5), &dir);
        assert!(done.log.is_empty() && matches!(done.outcome, Outcome::Disabled(_)));
    }

    /// A worker that cannot start leaves the folder as it was, a build's or a repair's: nothing to put back.
    #[test]
    fn a_worker_that_cannot_start_does_not_damage_the_folder() {
        let dir = folder("start");
        let launch = Launch { exe: PathBuf::from("/nonexistent/layr-worker"), args: vec![] };
        for mode in [Mode::Warm, Mode::Repair] {
            let done = hook_with(mode, &launch, &[], Some("ok"), &dir, me(), Duration::from_secs(5), Duration::from_secs(20));
            assert!(done.log.contains("cannot start the cache hook"), "{}", done.log);
            assert!(matches!(done.outcome, Outcome::Failed { restore: Restore::NotNeeded, .. }), "{:?}", done.outcome);
        }
    }

    /// The adapter sleeps past the limit: the parent stops the worker at the hard limit and reports a timeout.
    #[test]
    fn a_slow_adapter_is_stopped_at_the_time_limit() {
        let dir = folder("slow");
        let started = Instant::now();
        let done = hook("slow", &dir, me(), 100, 400);
        assert!(done.log.contains("timed out") && !done.outcome.uncertain() && !done.outcome.built(), "{}", done.log);
        assert!(started.elapsed() < Duration::from_secs(2), "the hook waited for the adapter");
    }

    /// The adapter writes into the folder after the limit. The worker is killed at the hard limit, so the write
    /// never happens: the folder is unchanged after the timeout, also after the time the write would have taken.
    #[test]
    fn a_timed_out_adapter_writes_nothing_after_the_limit() {
        let dir = folder("writes");
        let done = hook("slow-writes", &dir, me(), 200, 500);
        assert!(done.log.contains("timed out"), "{}", done.log);
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(names(&dir), vec!["kept.txt".to_string()], "the folder changed after the timeout");
        assert_eq!(std::fs::read_to_string(dir.join("kept.txt")).unwrap(), "before");
    }

    /// Hard kill with a copy: the adapter is stopped while it damages the folder, and the recovery worker puts
    /// the copy back. The folder is as it was, and the outcome says the processes were stopped; it stays marked
    /// (the step may have written a protected file).
    #[test]
    fn a_hard_kill_restores_the_folder_from_its_copy() {
        let dir = folder("hard-restore");
        // The adapter sleeps 3 s after its damage: a 2 s hard limit leaves a busy runner time to reach it.
        let done = hook("hard-restore", &dir, me(), 600, 2000);
        assert!(done.log.contains("timed out") && done.log.contains("processes stopped"), "{}", done.log);
        assert!(done.outcome.uncertain(), "{}", done.log);
        assert_eq!(names(&dir), vec!["kept.txt".to_string()]);
        assert_eq!(std::fs::read_to_string(dir.join("kept.txt")).unwrap(), "before");
        assert!(!copy_of(&dir).exists());
    }

    /// Hard kill without a way back: the folder is reported damaged, so the caller marks it.
    #[test]
    fn a_hard_kill_that_cannot_restore_reports_the_folder_damaged() {
        let dir = folder("hard-stuck");
        // The adapter sleeps 3 s after its damage: a 2 s hard limit leaves a busy runner time to reach it.
        let done = hook("hard-stuck", &dir, me(), 600, 2000);
        assert!(done.outcome.uncertain(), "{}", done.log);
        assert!(done.log.contains("marked damaged") && done.log.contains("needs a folder named elsewhere"), "{}", done.log);
    }
}
