//! The cargo adapter. The `sweep` list of `[workspace.metadata.layr-retest]` names the standard build
//! commands. The listing of their units compiles nothing, and it is the live set that `sweep` keeps.
//! `prune` applies that to a `target` folder next to `Cargo.toml`. See docs/cache-overlays.md.

pub(super) mod doctor;
pub mod layout;
#[cfg(test)]
mod prune_tests;
pub(super) mod relocate;
pub(super) mod sweep;

use crate::{fs::inspect, proc::cause_of, proc::LocalHost};
use anyhow::{anyhow, bail, Context, Result};
use layr_adapter::{
    gate,
    process::{kill_group, run, wait_child},
    transaction::copy_tree,
    CacheAdapter, Cause, Gate, Host, Inspection, Op, Outcome, Permit, Probe, Problem, Relocated, Restore, Spec, ToolVersion,
    Tools,
};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// The scratch folder of the raw profiles of the instrumented build in `target`. It is deleted after
/// each run and after each sweep. The one owner of its path.
pub fn profile_scratch(target: &Path) -> PathBuf {
    target.join("profraw")
}

/// `LLVM_PROFILE_FILE` of every cargo call that retest makes with the instrumented flags. Cargo runs
/// build scripts in these calls (the listings of the sweep too), and a build script without this
/// variable writes `default_*.profraw` into its package folder, which is the project.
pub fn cargo_profile_file(target: &Path) -> PathBuf {
    profile_scratch(target).join("other/%p.profraw")
}

/// The one owner of the cargo command of the layr tools (layr-retest calls it too). Cargo's color comes from the
/// user's env (`CARGO_TERM_COLOR=always` puts escape codes in front of its status lines), and the parsers match
/// those lines at their start. So every cargo command sets the color to `never`. The listing sets it again after
/// the project's env (see `list_units`), so no project setting can change it.
fn with_color(mut c: Command) -> Command {
    c.env("CARGO_TERM_COLOR", "never");
    c
}

/// The cargo command of the layr tools on this machine.
pub fn cargo_cmd() -> Command {
    with_color(LocalHost::prepare("cargo"))
}

/// The cargo command of an adapter: the host's command for cargo, with the same color.
pub(crate) fn host_cargo(host: &dyn Host) -> Result<Command> {
    Ok(with_color(host.command("cargo").map_err(|e| anyhow!("cannot run cargo: {e}"))?))
}

/// The host of the retest commands: the cargo listings and metadata stop at the limit. `LAYR_RETEST_CARGO_TIMEOUT`
/// (seconds) sets it, and the default is 600.
pub fn retest_host() -> LocalHost {
    let secs = std::env::var("LAYR_RETEST_CARGO_TIMEOUT").ok().and_then(|s| s.parse().ok()).unwrap_or(600);
    LocalHost::new(std::time::Duration::from_secs(secs))
}

/// `cargo metadata --no-deps` of the workspace at `root`. The host's time limit applies.
pub fn metadata(host: &dyn Host, root: &Path) -> Result<Value> {
    let mut cmd = host_cargo(host)?;
    cmd.args(["metadata", "--no-deps", "--format-version", "1"]).current_dir(root);
    Ok(serde_json::from_slice(&run(&mut cmd, Some(host.deadline())).context("cargo metadata")?)?)
}

/// Settings of `[workspace.metadata.layr-retest]` in the root `Cargo.toml`: `sweep` lists the standard
/// build commands (cargo arguments without `cargo`), `retest` lists the commands of the retest build
/// (`target/retest`), and `env` is the build env of every cargo call of retest and of the gate.
/// `env` is the one owner of the project's build env: `run`, `sweep` and `gate` apply it.
pub struct Settings {
    pub env: Vec<(String, String)>,
    /// The `sweep` list is set. Without it the sweep does nothing.
    pub listed: bool,
    pub commands: Vec<Vec<String>>,
    pub retest: Vec<Vec<String>>,
    /// `sweep` entries that build into a folder of their own below `target` (`{"target_dir", "args", "env"}`): a test
    /// that sets CARGO_TARGET_DIR to `target/<dir>` with another env gets that folder warm and pruned too.
    pub other_dirs: Vec<OtherDir>,
}

/// A `sweep` entry with its own target folder: `{"target_dir": "<folder below target>", "args": [...], "env": {...}}`.
#[derive(Debug, Clone, PartialEq)]
pub struct OtherDir {
    pub dir: String,
    pub args: Vec<String>,
    /// Over the project env (`env` of the table).
    pub env: Vec<(String, String)>,
}

/// The `sweep` entries that are objects (`OtherDir`).
fn other_dirs(cfg: &Value) -> Result<Vec<OtherDir>> {
    let mut out = Vec::new();
    for c in cfg["sweep"].as_array().into_iter().flatten().filter(|c| c.is_object()) {
        let dir = c["target_dir"].as_str().context("sweep: an object entry needs target_dir")?.to_string();
        if dir.is_empty() || dir.starts_with('/') || dir.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
            bail!("sweep: target_dir must be a folder below target");
        }
        let args = c["args"]
            .as_array()
            .context("sweep: an object entry needs args")?
            .iter()
            .map(|a| a.as_str().map(String::from).context("sweep: each argument is a string"))
            .collect::<Result<Vec<_>>>()?;
        let mut env = Vec::new();
        for (k, v) in c["env"].as_object().into_iter().flatten() {
            env.push((k.clone(), v.as_str().context("sweep: each env value is a string")?.to_string()));
        }
        out.push(OtherDir { dir, args, env });
    }
    Ok(out)
}

/// The cargo commands under `key` (`sweep` or `retest`): an array of arrays of strings. An object entry of `sweep`
/// is an `OtherDir`, read by `other_dirs`.
fn command_list(cfg: &Value, key: &str) -> Result<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    for c in cfg[key].as_array().into_iter().flatten().filter(|c| !(key == "sweep" && c.is_object())) {
        let args = c.as_array().with_context(|| format!("{key}: each command is an array of strings"))?;
        let strings =
            args.iter().map(|a| a.as_str().map(String::from).with_context(|| format!("{key}: each argument is a string")));
        commands.push(strings.collect::<Result<Vec<_>>>()?);
    }
    Ok(commands)
}

/// The environment variables that change cargo's unit hashes or the code that rustc and build scripts make
/// (docs/cache-overlays.md, section 6).
pub const KEY_ENV: &[&str] = &[
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTDOCFLAGS",
    "CARGO_INCREMENTAL",
    "CARGO_PROFILE_DEV_DEBUG",
    "CARGO_PROFILE_RELEASE_DEBUG",
    "CARGO_BUILD_TARGET",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "AR",
];

fn target_rustflags(name: &str) -> bool {
    name.strip_prefix("CARGO_TARGET_").and_then(|s| s.strip_suffix("_RUSTFLAGS")).is_some_and(|s| !s.is_empty())
}

fn cargo_home_dir(root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("CARGO_HOME").map(|home| root.join(home)).or_else(|| env("HOME").map(|home| Path::new(&home).join(".cargo")))
}

/// Config files in low-to-high precedence, paired with their paths for paths relative to a config file.
fn config_entries(root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<(PathBuf, toml::Table)>> {
    let mut dirs: Vec<_> = root.ancestors().map(|parent| parent.join(".cargo")).collect();
    dirs.reverse();
    let mut entries = Vec::new();
    for dir in cargo_home_dir(root, env).into_iter().chain(dirs) {
        // Cargo still prefers the extensionless config when both names exist.
        let legacy = dir.join("config");
        let path = if legacy.is_file() { legacy } else { dir.join("config.toml") };
        if path.is_file() {
            let text = std::fs::read_to_string(&path)?;
            let table = toml::from_str(&text).with_context(|| path.display().to_string())?;
            entries.push((path, table));
        }
    }
    Ok(entries)
}

pub fn config_files(root: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Vec<toml::Table>> {
    Ok(config_entries(root, env)?.into_iter().map(|(_, table)| table).collect())
}

/// The names of the per-OS tables of the `env` table (`std::env::consts::OS`).
const OS_TABLES: [&str; 2] = ["macos", "linux"];

/// The `env` table of `[workspace.metadata.layr-retest]` in `<root>/Cargo.toml`, read without cargo: the env that
/// retest and the gate pin for every cargo call. Empty when the file or the table is missing or bad.
pub fn pinned_env(root: &Path) -> Vec<(String, String)> {
    let doc = std::fs::read_to_string(root.join("Cargo.toml")).ok().and_then(|text| text.parse::<toml::Table>().ok());
    doc.map(|doc| manifest_env(&doc)).unwrap_or_default()
}

/// `pinned_env` of a parsed manifest.
fn manifest_env(doc: &toml::Table) -> Vec<(String, String)> {
    let env = doc.get("workspace").and_then(|w| w.get("metadata")).and_then(|m| m.get("layr-retest")).and_then(|r| r.get("env"));
    let Some(table) = env.and_then(|e| e.as_table()) else { return Vec::new() };
    let strings = |t: &toml::Table| t.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect::<Vec<_>>();
    let mut out = strings(table);
    // `macos = { ... }` and `linux = { ... }` apply on that OS only, over the plain values.
    if let Some(own) = table.get(std::env::consts::OS).and_then(|v| v.as_table()) {
        out.extend(strings(own));
    }
    out
}

/// Reads the retest settings of the workspace at `root`. Missing settings are empty. A missing `env` is empty too:
/// the listing then runs cargo with the default env of a build. A default that the build does not use changes the
/// unit hashes (release is not incremental by default), so `init` writes the env into the manifest instead.
pub fn settings(host: &dyn Host, root: &Path) -> Result<Settings> {
    settings_from_metadata(&metadata(host, root)?)
}

pub fn settings_from_metadata(meta: &Value) -> Result<Settings> {
    let cfg = &meta["metadata"]["layr-retest"];
    let entries = |obj: &serde_json::Map<String, serde_json::Value>| -> Result<Vec<(String, String)>> {
        obj.iter()
            .filter(|(k, v)| !(v.is_object() && OS_TABLES.contains(&k.as_str())))
            .map(|(k, v)| Ok((k.clone(), v.as_str().context("env: each value is a string")?.to_string())))
            .collect()
    };
    let env: Vec<(String, String)> = match cfg["env"].as_object() {
        Some(obj) => {
            let mut env = entries(obj)?;
            // `macos = { ... }` and `linux = { ... }` apply on that OS only, over the plain values.
            if let Some(own) = obj.get(std::env::consts::OS).and_then(|v| v.as_object()) {
                env.extend(entries(own)?);
            }
            env
        }
        None => Vec::new(),
    };
    Ok(Settings {
        env,
        listed: cfg["sweep"].as_array().is_some(),
        commands: command_list(cfg, "sweep")?,
        retest: command_list(cfg, "retest")?,
        other_dirs: other_dirs(cfg)?,
    })
}

/// The `RUSTC_WRAPPER` of a listing: it refuses every compile, so a listing never builds. Cargo asks the wrapper
/// for the version and the target information (they pass through), and a compile emits outputs (`--emit`), which it
/// refuses. Cargo prints `Dirty` before it compiles a unit, but a unit before the stale one can still compile before
/// the listing stops; the wrapper stops that too. The wrapper is not part of a unit's hash (a fresh unit stays fresh).
struct CompileGuard {
    dir: PathBuf,
    path: PathBuf,
}

impl Drop for CompileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn no_compile_wrapper() -> Result<CompileGuard> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    const SCRIPT: &str =
        "#!/bin/sh\ncase \" $* \" in *\" --emit\"*) echo LAYR_PRUNE_COMPILE_REFUSED >&2; exit 1 ;; esac\nexec \"$@\"\n";
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = loop {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("layr-nocompile-{}-{n}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => break dir,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("cannot create private Cargo wrapper folder"),
        }
    };
    let guard = CompileGuard { path: dir.join("rustc-wrapper"), dir };
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&guard.path)?;
    file.write_all(SCRIPT.as_bytes())?;
    Ok(guard)
}

/// The cargo arguments of a listing: `-v` names each unit that is not fresh before cargo compiles or runs
/// it, and `--message-format json` names the units. Both go before a `--` that ends the cargo arguments.
fn listing(args: &[String]) -> Result<Vec<String>> {
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut out = args.to_vec();
    let command = args.first().context("empty Cargo sweep command")?;
    let before = &args[..at];
    let no_run = match command.as_str() {
        "build" | "check" | "clippy" => false,
        "test" | "bench" => {
            anyhow::ensure!(!before.iter().any(|a| a == "--doc"), "Cargo doc tests cannot be listed without running them");
            !before.iter().any(|a| a == "--no-run")
        }
        _ => bail!("Cargo command {command} cannot be safely listed"),
    };
    let mut options = vec!["-v".to_string(), "--message-format".to_string(), "json".to_string()];
    if no_run {
        options.push("--no-run".into());
    }
    out.splice(at..at, options);
    Ok(out)
}

/// What the listing of the units of one folder found.
pub enum Listed {
    /// Every unit is fresh: the live set of each profile folder.
    Fresh(sweep::Plans),
    /// A unit is not fresh, named by cargo's status line or by its target. Nothing was built past it.
    NotFresh(String),
    /// Another cargo holds the build lock of the folder: the listing stopped before it waited for that cargo.
    /// The text names the process that holds the lock (see `lock_holder`).
    Busy(String),
}

/// The process that holds the lock file `lock`, named by pid and command. `except` is the pid of the waiting
/// cargo, which also has the file open. Native process tables are tried before `lsof`.
/// Diagnostics have a two-second budget. The text says `unknown` when neither finds a process.
fn lock_holder(host: &dyn Host, lock: &Path, except: u32) -> String {
    let mut pids: std::collections::BTreeSet<u32> = Default::default();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    pids.extend(proc_locks(lock));
    #[cfg(target_os = "macos")]
    pids.extend(macos_openers(lock, until));
    pids.remove(&except);
    if pids.is_empty() && std::time::Instant::now() < until {
        if let Ok(mut command) = host.command("lsof") {
            command.args(["-n", "-P", "-t"]).arg(lock).process_group(0);
            if let Ok(out) = run(&mut command, Some(until)) {
                pids.extend(String::from_utf8_lossy(&out).lines().filter_map(|line| line.trim().parse::<u32>().ok()));
            }
        }
        pids.remove(&except);
    }
    if pids.is_empty() {
        return format!("unknown (process tables and lsof name no process for {})", lock.display());
    }
    let named: Vec<String> = pids.iter().map(|p| format!("pid {p} ({})", command_name(host, *p, until))).collect();
    named.join(", ")
}

/// macOS file references, without lsof's scan of unrelated file metadata.
#[cfg(target_os = "macos")]
fn macos_openers(lock: &Path, until: std::time::Instant) -> Vec<u32> {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn proc_listpidspath(kind: u32, info: u32, path: *const c_char, flags: u32, buffer: *mut c_void, size: c_int) -> c_int;
    }
    let Ok(path) = CString::new(lock.as_os_str().as_bytes()) else { return Vec::new() };
    let (tx, rx) = std::sync::mpsc::channel();
    // Keep the caller's deadline even if a kernel query takes too long.
    std::thread::spawn(move || {
        const PROC_ALL_PIDS: u32 = 1;
        // SAFETY: path is NUL-terminated; a null buffer requests its required size.
        let size = unsafe { proc_listpidspath(PROC_ALL_PIDS, 0, path.as_ptr(), 0, std::ptr::null_mut(), 0) };
        if size <= 0 {
            return;
        }
        // Leave room for processes created between the two calls.
        let mut pids = vec![0i32; size as usize / std::mem::size_of::<i32>() + 256];
        let bytes = (pids.len() * std::mem::size_of::<i32>()) as c_int;
        // SAFETY: the buffer is aligned and writable for `bytes`; path remains alive.
        let count = unsafe { proc_listpidspath(PROC_ALL_PIDS, 0, path.as_ptr(), 0, pids.as_mut_ptr().cast(), bytes) };
        pids.truncate(count.max(0) as usize / std::mem::size_of::<i32>());
        let _ = tx.send(pids.into_iter().filter(|p| *p > 0).map(|p| p as u32).collect());
    });
    rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).unwrap_or_default()
}

/// The pids that hold a flock on the inode of `lock`, from `/proc/locks`. Empty without that file.
fn proc_locks(lock: &Path) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let Ok(ino) = std::fs::metadata(lock).map(|m| m.ino()) else { return Vec::new() };
    let table = std::fs::read_to_string("/proc/locks").unwrap_or_default();
    table
        .lines()
        .filter_map(|l| {
            // `1: FLOCK  ADVISORY  WRITE 1234 08:01:131 0 EOF`: the pid, then major:minor:inode.
            let f: Vec<&str> = l.split_whitespace().collect();
            let (pid, id) = (f.get(4)?, f.get(5)?);
            let inode: u64 = id.rsplit(':').next()?.parse().ok()?;
            (inode == ino).then(|| pid.parse().ok()).flatten()
        })
        .collect()
}

/// The command name of `pid`, or `?`.
fn command_name(host: &dyn Host, pid: u32, until: std::time::Instant) -> String {
    if std::time::Instant::now() >= until {
        return "?".into();
    }
    let Ok(mut command) = host.command("ps") else { return "?".into() };
    command.args(["-o", "comm=", "-p", &pid.to_string()]).process_group(0);
    run(&mut command, Some(until))
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "?".into())
}

/// The cargo home of a command: the last `CARGO_HOME` of its env, else the env of this process, else `~/.cargo`.
fn cargo_home(env: &[(String, String)]) -> PathBuf {
    let set = |v: &str| (!v.is_empty()).then(|| PathBuf::from(v));
    env.iter()
        .rev()
        .find(|(k, _)| k == "CARGO_HOME")
        .and_then(|(_, v)| set(v))
        .or_else(|| std::env::var("CARGO_HOME").ok().and_then(|v| set(&v)))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .unwrap_or_else(|| PathBuf::from(".cargo"))
}

/// Records `why` as the stop of a listing, unless an earlier stop came first, and kills the group.
fn halt(stop: &Mutex<Option<Listed>>, pid: u32, why: Listed) {
    let mut first = stop.lock().unwrap();
    if first.is_none() {
        *first = Some(why);
        kill_group(pid);
    }
}

/// Lists the units of `args` in the target folder `target` without building them. `CARGO_BUILD_JOBS=1`, and
/// the listing stops at the first unit that is not fresh. Cargo's `-v` prints `Dirty` for such a unit
/// before it compiles or runs anything, so the stop comes before a build step. The JSON `fresh: false` is
/// a second stop, for a cargo whose status text differs (cargo then builds that one unit). A `Blocking ...
/// directory` line means that another cargo holds a lock of the folder: the listing stops instead of waiting
/// for it, and names the holder. Other waits (the package cache) are waited for, and the time limit of the
/// host ends them: the group is killed and the listing is an error that names the holder. The listing runs in
/// its own process group. Any other failure is an error.
pub fn list_units(host: &dyn Host, root: &Path, target: &Path, env: &[(String, String)], args: &[String]) -> Result<Listed> {
    Ok(list_units_with(host, root, target, env, args, false)?.0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StalePackage {
    name: String,
    source: Option<PathBuf>,
}

fn stale_package(line: &str) -> StalePackage {
    let rest = line.strip_prefix("Dirty ").or_else(|| line.strip_prefix("Compiling ")).unwrap_or("");
    let name = rest.split_whitespace().next().unwrap_or("").to_string();
    let source = rest.split_once(" (").and_then(|(_, path)| path.split_once(')').map(|(path, _)| PathBuf::from(path)));
    StalePackage { name, source }
}

fn cargo_lines(reader: impl BufRead, mut each: impl FnMut(String)) -> std::io::Result<()> {
    for line in reader.lines() {
        each(line?);
    }
    Ok(())
}

/// The live set that the messages `out` of a successful build name: UTF-8, each line a known complete message.
fn build_plans(target: &Path, out: &[u8]) -> Result<sweep::Plans> {
    let text = std::str::from_utf8(out).context("Cargo output is no UTF-8")?;
    validate_messages(text.lines(), true)?;
    sweep::plan(target, text)
}

fn validate_messages<'a>(lines: impl IntoIterator<Item = &'a str>, success: bool) -> Result<()> {
    let mut finished = false;
    for line in lines.into_iter().filter(|line| !line.trim().is_empty()) {
        anyhow::ensure!(!finished, "Cargo output continues after completion");
        let message: Value = serde_json::from_str(line).context("invalid Cargo JSON output")?;
        match message["reason"].as_str() {
            Some("compiler-artifact") => {
                anyhow::ensure!(message["target"]["name"].is_string(), "Cargo artifact has no target name");
                let kinds = message["target"]["kind"].as_array().context("Cargo artifact has no target kind")?;
                anyhow::ensure!(!kinds.is_empty() && kinds.iter().all(Value::is_string), "invalid Cargo target kind");
                let files = message["filenames"].as_array().context("Cargo artifact has no filenames")?;
                anyhow::ensure!(
                    files.iter().all(Value::is_string)
                        && (!files.is_empty() || message["executable"].is_string())
                        && message["fresh"].is_boolean(),
                    "invalid Cargo artifact"
                );
            }
            Some("build-script-executed") => {
                anyhow::ensure!(message["out_dir"].is_string(), "Cargo build script has no output folder")
            }
            Some("compiler-message") => {}
            Some("build-finished") => {
                anyhow::ensure!(message["success"].as_bool() == Some(success), "invalid Cargo completion");
                finished = true;
            }
            _ => bail!("unknown Cargo JSON message"),
        }
    }
    anyhow::ensure!(finished, "Cargo listing has no completion message");
    Ok(())
}

fn list_units_with(
    host: &dyn Host,
    root: &Path,
    target: &Path,
    env: &[(String, String)],
    args: &[String],
    partial: bool,
) -> Result<(Listed, Vec<StalePackage>)> {
    // Cargo puts cross-target output under target/<triple>/<profile>, but host build scripts can
    // still use target/<profile>. Hold every matching profile lock while the copy and listing run.
    let profile = profile_of(args);
    let mut profiles = vec![target.join(&profile)];
    if target.is_dir() {
        for entry in std::fs::read_dir(target)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                profiles.push(entry.path().join(&profile));
            }
        }
    }
    let mut locks = Vec::new();
    for dir in profiles.into_iter().filter(|p| layout::Layout::has_units(p)) {
        let path = dir.join(".cargo-lock");
        let Ok(lock) = std::fs::File::open(&path) else {
            return Ok((Listed::Busy("missing cargo build lock".into()), Vec::new()));
        };
        match lock.try_lock() {
            Ok(()) => locks.push(lock),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Ok((Listed::Busy(lock_holder(host, &path, std::process::id())), Vec::new()))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock the cargo build lock"),
        }
    }
    let result = list_snapshot(host, root, target, env, args, partial);
    unlock_all(&locks);
    result
}

/// Releases each flock before its file closes. A child that another thread forks keeps a copy of every
/// descriptor until it runs exec, so a lock released only by the close stays held for that time, and the
/// sweep that follows sees its own listing as a busy build.
pub(crate) fn unlock_all(locks: &[std::fs::File]) {
    for lock in locks {
        let _ = lock.unlock();
    }
}

/// Cargo may delete stale outputs before it reports `Dirty`. List a private copy so that a skipped
/// listing cannot change the cache. Never follow links from the copy back into the original tree.
fn list_snapshot(
    host: &dyn Host,
    root: &Path,
    target: &Path,
    env: &[(String, String)],
    args: &[String],
    partial: bool,
) -> Result<(Listed, Vec<StalePackage>)> {
    let cargo_args = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    if cargo_args
        .iter()
        .any(|a| a == "--target-dir" || a.starts_with("--target-dir=") || a == "--config" || a.starts_with("--config="))
    {
        bail!("the listing cannot use --target-dir or --config; use a sweep target_dir entry instead");
    }
    fn check_tree(dir: &Path) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() || !(kind.is_dir() || kind.is_file()) {
                bail!("cannot safely list a target with links or special files: {}", entry.path().display());
            }
            if kind.is_dir() {
                check_tree(&entry.path())?;
            }
        }
        Ok(())
    }
    // Cargo can run an already compiled build script after reporting it stale. Disable those
    // executables in the private copy before starting Cargo; the original target stays unchanged.
    fn block_build_scripts(dir: &Path, in_build: bool) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                block_build_scripts(&entry.path(), in_build || entry.file_name() == "build")?;
            } else if in_build
                && kind.is_file()
                && (entry.file_name().to_string_lossy().starts_with("build-script-")
                    || entry.file_name().to_string_lossy().starts_with("build_script_"))
            {
                let mut permissions = entry.metadata()?.permissions();
                permissions.set_mode(permissions.mode() & !0o111);
                std::fs::set_permissions(entry.path(), permissions)?;
            }
        }
        Ok(())
    }
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = target.parent().context("target has no parent")?;
    let scratch = loop {
        use std::os::unix::fs::DirBuilderExt;
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = parent.join(format!(".layr-cargo-list-{}-{n}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => break Scratch(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("cannot create cargo listing folder"),
        }
    };
    let copy = scratch.0.join("target");
    if target.exists() {
        if target.symlink_metadata()?.file_type().is_symlink() {
            bail!("cannot safely list a target that is a symbolic link");
        }
        check_tree(target)?;
        copy_tree(host, target, &copy).context("cannot copy cargo target for listing")?;
        check_tree(&copy)?;
    } else {
        std::fs::create_dir(&copy)?;
    }
    block_build_scripts(&copy, false)?;
    match list_units_in(host, root, &copy, env, args, partial)? {
        (Listed::Fresh(plans), dirty) => {
            let mut mapped = sweep::Plans::new();
            for (path, live) in plans {
                mapped.insert(target.join(path.strip_prefix(&copy)?), live);
            }
            Ok((Listed::Fresh(mapped), dirty))
        }
        other => Ok(other),
    }
}

fn list_units_in(
    host: &dyn Host,
    root: &Path,
    target: &Path,
    env: &[(String, String)],
    args: &[String],
    partial: bool,
) -> Result<(Listed, Vec<StalePackage>)> {
    let mut c = host_cargo(host)?;
    let mut list_args = listing(args)?;
    if partial {
        let at = list_args.iter().position(|a| a == "--").unwrap_or(list_args.len());
        list_args.insert(at, "--keep-going".into());
    }
    c.args(list_args).current_dir(root).env("CARGO_TARGET_DIR", target).env("CARGO_BUILD_JOBS", "1");
    c.envs(env.iter().map(|(k, v)| (k, v))).env("CARGO_TARGET_DIR", target).env("LLVM_PROFILE_FILE", cargo_profile_file(target));
    // Set after the project's env: the listing must not compile, whatever the project's wrapper is.
    let wrapper = no_compile_wrapper()?;
    c.env("RUSTC_WRAPPER", &wrapper.path);
    // Set last: the project's env cannot turn the color back on (see `cargo_cmd`).
    let mut c = with_color(c);
    c.process_group(0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().with_context(|| format!("cannot start cargo {}", args.join(" ")))?;
    let pid = child.id();
    let (out, err) = (child.stdout.take().context("cargo stdout")?, child.stderr.take().context("cargo stderr")?);
    let stop: Arc<Mutex<Option<Listed>>> = Arc::default();
    let waited: Arc<Mutex<Option<(String, Option<PathBuf>)>>> = Arc::default();
    let dirty: Arc<Mutex<Vec<StalePackage>>> = Arc::default();
    let errors: Arc<Mutex<Vec<String>>> = Arc::default();
    let refused: Arc<Mutex<usize>> = Arc::default();
    let (lines_tx, lines_rx) = std::sync::mpsc::channel::<Vec<String>>();
    let (errs_tx, errs_rx) = std::sync::mpsc::channel::<()>();
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            if let Err(e) = cargo_lines(BufReader::new(out), |line| {
                if let Some(name) = sweep::not_fresh(&line) {
                    halt(&stop, pid, Listed::NotFresh(format!("{name} is not fresh")));
                }
                lines.push(line);
            }) {
                halt(&stop, pid, Listed::NotFresh(format!("cannot read Cargo output: {e}")));
            }
            let _ = lines_tx.send(lines);
        });
    }
    {
        let (stop, waited, dirty, errors, refused) =
            (stop.clone(), waited.clone(), dirty.clone(), errors.clone(), refused.clone());
        let home = cargo_home(env);
        let wrapper_line = format!("Running `{} ", wrapper.path.display());
        std::thread::spawn(move || {
            if let Err(e) = cargo_lines(BufReader::new(err), |line| {
                let t = line.trim_start();
                if t.starts_with("Blocking ") && t.contains("directory") {
                    // Stop cargo before doing potentially slow process diagnostics.
                    halt(&stop, pid, Listed::Busy(String::new()));
                } else if t.starts_with("Blocking ") {
                    eprintln!("layr-retest: cargo waits: {t}");
                    *waited.lock().unwrap() =
                        Some((t.to_string(), t.contains("package cache").then(|| home.join(".package-cache"))));
                } else if partial && (t.starts_with("Dirty ") || t.starts_with("Compiling ")) {
                    let package = stale_package(t);
                    let mut d = dirty.lock().unwrap();
                    if !d.contains(&package) {
                        d.push(package);
                    }
                } else if partial && t.starts_with(&wrapper_line) && t.contains("--crate-name build_script_") {
                    halt(&stop, pid, Listed::NotFresh("a build script needs compilation".into()));
                } else if partial && t.starts_with(&wrapper_line) {
                    // The wrapper refuses compilation before rustc can write an output.
                } else if partial && t == "LAYR_PRUNE_COMPILE_REFUSED" {
                    *refused.lock().unwrap() += 1;
                } else if partial && t.starts_with("error:") {
                    errors.lock().unwrap().push(t.to_string());
                } else if ["Dirty ", "Compiling ", "Running "].iter().any(|p| t.starts_with(p)) {
                    halt(&stop, pid, Listed::NotFresh(t.to_string()));
                }
            }) {
                halt(&stop, pid, Listed::NotFresh(format!("cannot read Cargo errors: {e}")));
            }
            let _ = errs_tx.send(());
        });
    }
    let (status, late) =
        wait_child(&mut child, Some(host.deadline())).with_context(|| format!("cannot wait for cargo {}", args.join(" ")))?;
    let _ = std::fs::remove_dir_all(profile_scratch(target));
    if let Some(stopped) = stop.lock().unwrap().take() {
        return Ok((stopped, Vec::new()));
    }
    if late {
        let why = waited
            .lock()
            .unwrap()
            .take()
            .map(|(message, lock)| {
                let holder =
                    lock.map(|p| lock_holder(host, &p, pid)).unwrap_or_else(|| "unknown (layr does not know this lock)".into());
                format!("{message}; holder: {holder}")
            })
            .unwrap_or_default();
        bail!("the cargo listing of {} reached its time limit while it waited: {why}", args.join(" "));
    }
    // The readers finish before the stop is final: a line that was read after the exit can still stop the listing.
    let lines = lines_rx.recv_timeout(std::time::Duration::from_secs(5)).ok();
    let errs_done = errs_rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
    let dirty = std::mem::take(&mut *dirty.lock().unwrap());
    if let Some(stopped) = stop.lock().unwrap().take() {
        return Ok((stopped, dirty));
    }
    let (Some(lines), true) = (lines, errs_done) else {
        bail!("the cargo listing of {} kept its output open; a process outside its group holds it", args.join(" "));
    };
    let errors = errors.lock().unwrap();
    let refusals = *refused.lock().unwrap();
    let expected_errors = !errors.is_empty()
        && errors.len() == refusals
        && errors.iter().all(|line| {
            line.strip_prefix("error: could not compile `")
                .and_then(|rest| rest.split_once('`'))
                .is_some_and(|(package, _)| dirty.iter().any(|item| item.name == package))
        });
    if !status.success() && !(partial && !dirty.is_empty() && expected_errors) {
        bail!("cargo {} failed", args.join(" "));
    }
    validate_messages(lines.iter().map(String::as_str), status.success())?;
    Ok((Listed::Fresh(sweep::plan(target, &lines.join("\n"))?), dirty))
}

/// The live units of the target folder. A partial listing keeps every workspace unit in the
/// affected profiles and is accepted only when the stale units are workspace members.
pub fn live_units(
    host: &dyn Host,
    root: &Path,
    target: &Path,
    env: &[(String, String)],
    commands: &[Vec<String>],
) -> Result<Listed> {
    let mut live = sweep::Plans::new();
    let mut members: Option<Vec<WorkspaceMember>> = None;
    let mut keep = std::collections::BTreeSet::new();
    for args in commands {
        match list_units(host, root, target, env, args)? {
            Listed::Fresh(units) => sweep::merge(&mut live, units),
            Listed::NotFresh(why) => {
                if members.is_none() {
                    members = Some(workspace_members(host, root)?);
                }
                let workspace = members.as_deref().unwrap_or_default();
                match list_units_with(host, root, target, env, args, true)? {
                    (Listed::Fresh(units), dirty) => {
                        if let Some(other) = dirty.iter().find(|package| !workspace_contains(workspace, package)) {
                            return Ok(Listed::NotFresh(format!("{why}; {} is not a workspace member", other.name)));
                        }
                        sweep::merge(&mut live, units);
                        // A cross-target listing may not enumerate the host profile: below, only listed ones count.
                        keep.extend([profile_folder(target, args)?, target.join(profile_of(args))]);
                    }
                    (Listed::NotFresh(more), _) => return Ok(Listed::NotFresh(format!("{why}; {more}"))),
                    (busy, _) => return Ok(busy),
                }
            }
            busy => return Ok(busy),
        }
    }
    if let Some(workspace) = &members {
        let names: Vec<String> = workspace.iter().map(|member| member.name.clone()).collect();
        // Only a profile that Cargo named an output in is swept: one with none is a skip, not an empty sweep.
        for profile in keep {
            let Some(members) = live.get_mut(&profile) else {
                continue;
            };
            for unit in layout::Layout::units(&profile)? {
                if names.iter().any(|name| name == &unit.name) {
                    members.hashes.insert(unit.hash);
                }
            }
            members.crates.extend(names.iter().map(|name| name.replace('-', "_")));
            // A partly observed profile does not name every target: each incremental folder stays.
            let incremental = layout::entries(&profile.join("incremental"))?;
            members
                .targets
                .extend(incremental.into_iter().filter_map(|e| Some(e.file_name().to_str()?.rsplit_once('-')?.0.to_string())));
        }
    }
    Ok(Listed::Fresh(live))
}

struct WorkspaceMember {
    name: String,
    source: PathBuf,
}

fn workspace_contains(workspace: &[WorkspaceMember], package: &StalePackage) -> bool {
    let source = package.source.as_ref().and_then(|path| path.canonicalize().ok());
    workspace.iter().any(|member| member.name == package.name && source.as_ref() == Some(&member.source))
}

fn workspace_members(host: &dyn Host, root: &Path) -> Result<Vec<WorkspaceMember>> {
    let meta = metadata(host, root)?;
    let ids = meta["workspace_members"].as_array().context("cargo metadata has no workspace members")?;
    let packages = meta["packages"].as_array().context("cargo metadata has no packages")?;
    let mut members = Vec::new();
    for id in ids {
        let id = id.as_str().context("invalid workspace member id")?;
        let package = packages.iter().find(|p| p["id"].as_str() == Some(id)).context("workspace member has no package")?;
        let name = package["name"].as_str().context("workspace member has no name")?.to_string();
        let manifest = package["manifest_path"].as_str().context("workspace member has no manifest")?;
        let source = Path::new(manifest).parent().context("workspace manifest has no folder")?.canonicalize()?;
        members.push(WorkspaceMember { name, source });
    }
    anyhow::ensure!(!members.is_empty(), "cargo metadata has no workspace members");
    Ok(members)
}

/// The value of the cargo option `name` (`--target`) among the cargo arguments (before `--`): `--target <value>`, else
/// `--target=<value>`.
pub fn option_of(args: &[String], name: &str) -> Option<String> {
    let own = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    let separate = own.iter().position(|a| a == name).and_then(|i| own.get(i + 1)).cloned();
    separate.or_else(|| own.iter().find_map(|a| a.strip_prefix(name)?.strip_prefix('=')).map(String::from))
}

fn profile_folder(target: &Path, args: &[String]) -> Result<PathBuf> {
    let base = match option_of(args, "--target") {
        Some(t) => {
            anyhow::ensure!(
                !t.is_empty() && t != "." && t != ".." && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
                "unsupported Cargo target path"
            );
            target.join(t)
        }
        None => target.to_path_buf(),
    };
    let profile = profile_of(args);
    anyhow::ensure!(
        !profile.is_empty()
            && profile != "."
            && profile != ".."
            && profile.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        "unsupported Cargo profile"
    );
    Ok(base.join(profile))
}

/// The profile folder that a cargo command builds into: `--profile <name>` (`dev` and `test` are `debug`, `bench`
/// is `release`), `--release` is `release`, and the default is `debug`. Only the cargo arguments count (before `--`).
pub fn profile_of(args: &[String]) -> String {
    let own = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    match option_of(args, "--profile").as_deref() {
        Some("dev") | Some("test") => "debug".to_string(),
        Some("bench") => "release".to_string(),
        Some(p) => p.to_string(),
        None if own.first().is_some_and(|a| a == "bench") || own.iter().any(|a| release_flag(a)) => "release".to_string(),
        None => "debug".to_string(),
    }
}

fn release_flag(arg: &str) -> bool {
    arg == "--release"
        || arg
            .strip_prefix('-')
            .is_some_and(|flags| flags.contains('r') && flags.chars().all(|flag| matches!(flag, 'q' | 'v' | 'r')))
}

/// The live units of each profile folder, listed on its own: the commands of one profile name only that profile's
/// units. A profile whose command is not fresh is `NotFresh` (its folder is kept), and the other profiles still
/// count, so a stale release command does not block the debug folder.
pub fn live_by_profile(
    host: &dyn Host,
    root: &Path,
    target: &Path,
    env: &[(String, String)],
    commands: &[Vec<String>],
) -> Result<Vec<(String, Vec<Vec<String>>, Listed)>> {
    let mut groups: std::collections::BTreeMap<String, Vec<Vec<String>>> = std::collections::BTreeMap::new();
    for args in commands {
        groups.entry(profile_of(args)).or_default().push(args.clone());
    }
    let mut out = Vec::new();
    for (profile, cmds) in groups {
        let listed = live_units(host, root, target, env, &cmds)?;
        out.push((profile, cmds, listed));
    }
    Ok(out)
}

/// Sweeps each profile folder of `plans` under its cargo lock: the freed bytes, the entries that could not be removed
/// (a lock that cannot be taken counts its folder), and the profile folders skipped because their lock is busy. A dry
/// run counts only. Every folder is planned, under its lock, before the first removal: one that cannot be read removes
/// nothing anywhere. Nothing that is or holds a folder of `keep` (target folders of commands that this sweep did not
/// list) goes.
pub fn sweep_plans(
    permit: &Permit,
    plans: &sweep::Plans,
    keep: &[PathBuf],
    dry: bool,
) -> std::result::Result<sweep::Swept, Problem> {
    permit.check(&SPEC, Op::Sweep)?;
    let (mut all, mut locks) = (sweep::Swept::default(), Vec::new());
    let mut planned = || {
        let mut doomed = Vec::new();
        for (profile, live) in plans {
            if !dry {
                match sweep::lock(profile) {
                    Ok(Some(lock)) => locks.push(lock),
                    // A busy lock, or one that cannot be taken: the folder stays, and the others go on.
                    held => {
                        (all.busy, all.failed) = (all.busy + usize::from(held.is_ok()), all.failed + usize::from(held.is_err()));
                        continue;
                    }
                }
            }
            let unread = |e: std::io::Error| Problem::new(Cause::NoBuildMessages, format!("{}: {e}", profile.display()));
            doomed.extend(sweep::doomed(profile, live).map_err(unread)?.into_iter().filter(|p| sweep::holds_no_profile(plans, keep, p)));
        }
        Ok(sweep::remove_all(&doomed, dry))
    };
    let swept = planned();
    unlock_all(&locks);
    let one = swept?;
    (all.freed, all.failed) = (one.freed, all.failed + one.failed);
    Ok(all)
}

/// Whether a build wrote a profile folder in `target` (`<target>/<profile>/.fingerprint`, any profile). The
/// listing names the profiles itself, so a folder with only a release or a custom profile is swept too.
pub fn built(target: &Path) -> bool {
    std::fs::read_dir(target).into_iter().flatten().flatten().any(|e| layout::Layout::has_units(&e.path()))
}

/// A top-level folder of `target` that no `sweep` command makes (another `--target` triple, a custom profile, `doc`)
/// goes when no build wrote into it for this time.
const UNLISTED_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// The top-level folders of `target` that the `sweep` commands make: their profile folders and their `--target`
/// triples. `retest` (layr-retest) and the profile scratch folder are kept too.
fn listed_dirs(commands: &[Vec<String>]) -> std::collections::BTreeSet<String> {
    let mut out: std::collections::BTreeSet<String> = ["retest".to_string()].into();
    out.extend(profile_scratch(Path::new("")).file_name().map(|n| n.to_string_lossy().into_owned()));
    for args in commands {
        out.insert(profile_of(args));
        let own = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
        for (i, a) in own.iter().enumerate() {
            if a == "--target" {
                out.extend(own.get(i + 1).cloned());
            } else if let Some(t) = a.strip_prefix("--target=") {
                out.insert(t.to_string());
            }
        }
    }
    out
}

/// The newest modification time of `dir`, its entries and their entries. A build writes there (cargo's
/// `.cargo-lock` and `.fingerprint`, the files of `doc`), so it tells when a build last used the folder.
fn newest_write(dir: &Path) -> std::io::Result<std::time::SystemTime> {
    let time = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified());
    let mut newest = time(dir)?;
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        newest = newest.max(time(&e.path())?);
        if e.file_type()?.is_dir() {
            for f in std::fs::read_dir(e.path())? {
                newest = newest.max(time(&f?.path())?);
            }
        }
    }
    Ok(newest)
}

/// The top-level folders of `target` that no listed command makes and that no build wrote into for
/// `UNLISTED_AGE` before `now`. Files and symbolic links at the top level stay.
#[cfg(test)]
fn stale_unlisted(target: &Path, commands: &[Vec<String>], now: std::time::SystemTime) -> std::io::Result<Vec<PathBuf>> {
    stale_unlisted_but(target, commands, &[], now)
}

/// `stale_unlisted`, keeping the top-level folders of `other` (the `target_dir` of `OtherDir` entries) too.
pub fn stale_unlisted_but(
    target: &Path,
    commands: &[Vec<String>],
    other: &[OtherDir],
    now: std::time::SystemTime,
) -> std::io::Result<Vec<PathBuf>> {
    let mut listed = listed_dirs(commands);
    listed.extend(other.iter().filter_map(|o| o.dir.split('/').next().map(String::from)));
    let mut out = Vec::new();
    for e in std::fs::read_dir(target)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if listed.contains(&name) || !e.file_type()?.is_dir() {
            continue;
        }
        if now.duration_since(newest_write(&e.path())?).is_ok_and(|age| age >= UNLISTED_AGE) {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The cargo adapter (`layr-adapter`): `target` next to `Cargo.toml`.
pub struct Cargo;

const TOOL_SELECTORS: &[&str] = &["RUSTUP_TOOLCHAIN", "RUSTUP_HOME", "CARGO_HOME"];

pub static SPEC: Spec = Spec {
    name: "cargo",
    folder: "target",
    beside: "Cargo.toml",
    unless_beside: &[],
    import_beside: "Cargo.toml",
    bin_dirs: &[".cargo/bin", "/opt/homebrew/opt/rustup/bin"],
    locks: &[".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"],
    portable: true,
    key_env: KEY_ENV,
    key_env_like: |name| name == "CARGO_BUILD_RUSTFLAGS" || target_rustflags(name),
    probes: &[
        Probe { program: "rustc", args: &["-vV"], env: TOOL_SELECTORS, key: true },
        // The writer of the formats that relocation and the sweep read; not part of the key.
        Probe { program: "cargo", args: &["-V"], env: TOOL_SELECTORS, key: false },
    ],
    gates: &[
        Gate { op: Op::Relocate, program: "cargo", from: [1, 100, 0], until: None, except: &[] },
        Gate { op: Op::Sweep, program: "cargo", from: [1, 100, 0], until: None, except: &[] },
    ],
    recipe: None,
};

/// The permit to sweep what a cargo build of the project at `root` with `env` lists as live, before its private layout
/// is read: `cargo -V` run as that build runs. That cargo is the reader of the profile folders, and its listing names
/// all they keep; another writer's entries are not in it.
pub fn sweep_permit<'a>(
    host: &dyn Host,
    root: &Path,
    env: impl IntoIterator<Item = &'a (String, String)>,
) -> std::result::Result<Permit, Problem> {
    let version = host_cargo(host).and_then(|mut c| {
        c.arg("-V").current_dir(root).envs(env.into_iter().map(|(k, v)| (k, v)));
        Ok(run(&mut c, Some(host.deadline()))?)
    });
    let tools = version.ok().and_then(|out| ToolVersion::of("cargo", &String::from_utf8_lossy(&out)));
    let tools: Tools = tools.map(|v| ("cargo".to_owned(), v)).into_iter().collect();
    gate(&SPEC, Op::Sweep, &tools, &tools)
}

impl CacheAdapter for Cargo {
    fn spec(&self) -> &'static Spec {
        &SPEC
    }

    fn pins(&self, folder: &Path) -> Vec<(String, String)> {
        folder.parent().map(pinned_env).unwrap_or_default()
    }

    fn warm(&self, host: &dyn Host, folder: &Path, _tools: &Tools) -> Outcome {
        warm(host, folder)
    }

    fn inspect(&self, host: &dyn Host, project: &Path, folders: &[&Path]) -> Inspection {
        Inspection {
            findings: inspect(host, || doctor::check(host, project, folders)).unwrap_or_default(),
            store: inspect(host, || doctor::store(host, project)).flatten(),
        }
    }

    fn relocate(&self, permit: &Permit, folder: &Path, at: &Path) -> std::result::Result<Relocated, Problem> {
        permit.check(&SPEC, Op::Relocate)?;
        // A refusal keeps its cause (`cargo.foreign-generated-output`).
        relocate::relocate(folder, at)
            .map_err(|e| e.downcast().unwrap_or_else(|e| Problem::new(Cause::RelocationFailed, format!("{e:#}"))))
    }
}

/// Builds the `sweep` commands of the project into `target`, with the project env, then removes the output that
/// they no longer need (docs/cache-overlays.md, section 19). It may fetch crates (a merged change can add a
/// dependency). A failed build leaves `target` consistent: cargo writes each output whole, so nothing is to be put
/// back. Every command runs, also after one fails: a crate that does not compile leaves only the units of that command
/// cold, not the other profiles and target folders. The problem names each failed command. Only when every command
/// succeeded and wrote cargo's messages do those messages name the live set, and the rest of each profile folder they
/// name goes, with the old unlisted folders (issue #195); otherwise nothing is removed and the outcome says why. A busy
/// lock skips only its profile folder.
pub fn warm(host: &dyn Host, target: &Path) -> Outcome {
    let not_built = |cause, detail: String| Outcome::failed(cause, detail, Restore::NotNeeded);
    let Some(root) = SPEC.root(target) else {
        return not_built(Cause::NotConfigured, "cargo needs a folder named target next to Cargo.toml".into());
    };
    let cfg = match settings(host, root) {
        Ok(cfg) if cfg.listed && !(cfg.commands.is_empty() && cfg.other_dirs.is_empty()) => cfg,
        Ok(_) => {
            let detail = "no command in a `sweep` list under [workspace.metadata.layr-retest] in Cargo.toml";
            return not_built(Cause::NotConfigured, detail.into());
        }
        Err(e) => return not_built(cause_of(&e, Cause::BuildFailed), format!("{e:#}")),
    };
    let builds = cfg.commands.iter().map(|args| (target.to_path_buf(), args, &[][..], format!("cargo {}", args.join(" "))));
    let others = cfg.other_dirs.iter().map(|o| {
        (target.join(&o.dir), &o.args, o.env.as_slice(), format!("cargo {} (target/{})", o.args.join(" "), o.dir))
    });
    // The failed commands, and whether each of them stopped at the deadline.
    let (mut failed, mut timed_out) = (Vec::new(), true);
    // The live set of each profile folder; the first reason why there is none. The permit of each environment's cargo
    // comes before its private layout is read; one that is refused removes nothing.
    let mut live: std::result::Result<sweep::Plans, Problem> = Ok(sweep::Plans::new());
    let mut permit = None;
    for (dir, args, extra, shown) in builds.chain(others) {
        let (args, json) = with_messages(&keep_going(args));
        let ran = host_cargo(host).and_then(|mut c| {
            c.args(&args).current_dir(root).env("CARGO_TARGET_DIR", &dir).envs(cfg.env.iter().chain(extra).map(|(k, v)| (k, v)));
            // The color again after the project's env: the parsers of later steps read plain text.
            c.env("CARGO_TERM_COLOR", "never");
            Ok(run(&mut c, Some(host.deadline()))?)
        });
        let out = match ran {
            Ok(out) => out,
            Err(e) => {
                timed_out &= cause_of(&e, Cause::BuildFailed) == Cause::TimedOut;
                failed.push(format!("{shown}: {e:#}"));
                continue;
            }
        };
        if live.is_ok() {
            match sweep_permit(host, root, cfg.env.iter().chain(extra)) {
                Ok(admitted) => permit = Some(admitted),
                Err(problem) => live = Err(problem),
            }
        }
        // Every line must be a known, complete message of a build that succeeded.
        let plans = match json {
            _ if live.is_err() => continue,
            true => build_plans(&dir, &out),
            false => Err(anyhow!("it writes no build messages")),
        };
        match (plans, &mut live) {
            (Ok(plans), Ok(all)) => sweep::merge(all, plans),
            (Err(e), Ok(_)) => live = Err(Problem::new(Cause::NoBuildMessages, format!("{shown}: {e:#}"))),
            _ => {}
        }
    }
    if !failed.is_empty() {
        let cause = if timed_out { Cause::TimedOut } else { Cause::BuildFailed };
        return Outcome::failed(cause, failed.join("\n"), Restore::NotNeeded);
    }
    // Without a complete live set nothing goes, the old unlisted folders neither.
    let (live, permit) = match (live, permit) {
        (Ok(live), Some(permit)) if !live.is_empty() => (live, permit),
        (Err(problem), _) => return Outcome::Skipped { problem },
        _ => return Outcome::Skipped { problem: Problem::new(Cause::NoBuildMessages, "the build messages name no unit") },
    };
    // The folders that no listed command makes have no live set: an old one goes (issue #195), unless it holds a profile
    // that the build named (a target of cargo's configuration). Planned before the first removal, as the profiles are.
    let unlisted = match stale_unlisted_but(target, &cfg.commands, &cfg.other_dirs, std::time::SystemTime::now()) {
        Ok(unlisted) => unlisted.into_iter().filter(|dir| sweep::holds_no_profile(&live, &[], dir)).collect::<Vec<_>>(),
        Err(e) => {
            return Outcome::Skipped { problem: Problem::new(Cause::NoBuildMessages, format!("{}: {e}", target.display())) }
        }
    };
    let mut done = match sweep_plans(&permit, &live, &[], false) {
        Ok(done) => done,
        Err(problem) => return Outcome::Skipped { problem },
    };
    // Every profile folder busy: nothing was swept, and the unlisted folders wait too.
    if done.busy == live.len() && done.failed == 0 {
        return Outcome::Skipped { problem: Problem::new(Cause::LockUnavailable, "no profile folder has a free lock") };
    }
    let gone = sweep::remove_all(&unlisted, false);
    (done.freed, done.failed) = (done.freed + gone.freed, done.failed + gone.failed);
    let problem = match (done.failed, done.busy) {
        (0, 0) => return Outcome::Done { freed: done.freed },
        (0, busy) => Problem::new(Cause::LockUnavailable, format!("{busy} profile folder(s) not swept (no free lock)")),
        (n, _) => Problem::new(Cause::RemoveFailed, format!("{n} entries could not be removed")),
    };
    Outcome::Partial { freed: done.freed, problem }
}

/// The arguments of a warm command with cargo's JSON messages on stdout (`--message-format
/// json-render-diagnostics`, so the diagnostics stay text), and whether the command writes them: `build`, `check`,
/// `clippy`, `test` and `bench` do. Other commands (such as `nextest list`) take their arguments as they are.
fn with_messages(args: &[String]) -> (Vec<String>, bool) {
    let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let build = matches!(args.first().map(String::as_str), Some("build" | "check" | "clippy" | "test" | "bench"));
    // A command that names a format itself keeps it; the validator of the messages decides whether they name the build.
    let mut out = args.to_vec();
    if build && !args[..at].iter().any(|a| a.starts_with("--message-format")) {
        out.insert(at, "--message-format=json-render-diagnostics".to_string());
    }
    (out, build)
}

/// The arguments of a warm command: `build`, `check`, `clippy` and `doc` get `--keep-going`, so a crate that
/// does not compile leaves only itself and its dependents cold. The flag changes no unit hash. Other commands
/// (such as `nextest list`) take their arguments as they are.
fn keep_going(args: &[String]) -> Vec<String> {
    let mut out = args.to_vec();
    if matches!(args.first().map(String::as_str), Some("build" | "check" | "clippy" | "doc"))
        && !args.iter().any(|a| a == "--keep-going")
    {
        // Before a `--` that passes the rest to a tool (clippy lints).
        let at = out.iter().position(|a| a == "--").unwrap_or(out.len());
        out.insert(at, "--keep-going".to_string());
    }
    out
}

#[cfg(test)]
mod profile_tests {
    #[test]
    fn profile_flags_and_bench_choose_the_right_folder() {
        for (args, expected) in [
            (&["bench"][..], "release"),
            (&["build", "-r"], "release"),
            (&["build", "-qr"], "release"),
            (&["bench", "--profile=dev"], "debug"),
            (&["test", "--", "-r"], "debug"),
        ] {
            let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
            assert_eq!(super::profile_of(&args), expected);
        }
    }
}

#[cfg(test)]
mod unlock_tests {
    use super::unlock_all;
    use std::fs::{File, TryLockError};

    /// A descriptor copy (what a child that another thread forks holds until exec) keeps a flock that only
    /// the close of the original released: the next lock of the file is refused. `unlock_all` releases it.
    #[test]
    fn a_released_build_lock_is_free_while_a_copy_of_its_descriptor_lives() {
        let dir = std::env::temp_dir().join(format!("layr-unlock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".cargo-lock");
        std::fs::write(&path, "").unwrap();

        let closed_only = File::open(&path).unwrap();
        closed_only.try_lock().unwrap();
        let copy = closed_only.try_clone().unwrap();
        drop(closed_only);
        assert!(matches!(File::open(&path).unwrap().try_lock(), Err(TryLockError::WouldBlock)), "the copy holds the lock");
        // A child that another test forks meanwhile keeps this description too: release it explicitly.
        unlock_all(std::slice::from_ref(&copy));
        drop(copy);

        let released = File::open(&path).unwrap();
        released.try_lock().unwrap();
        let copy = released.try_clone().unwrap();
        unlock_all(std::slice::from_ref(&released));
        drop(released);
        File::open(&path).unwrap().try_lock().expect("an unlocked file is free while a copy lives");
        drop(copy);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod pinned_env_tests {
    use super::pinned_env;

    #[test]
    fn the_table_of_this_os_applies_over_the_plain_values() {
        let root = std::env::temp_dir().join(format!("layr-pinned-env-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace.metadata.layr-retest]\nenv = { CARGO_INCREMENTAL = \"1\", CC = \"cc\", macos = { CC = \"mac-cc\", SDKROOT = \"sdk\" }, linux = { CC = \"linux-cc\" } }\n",
        )
        .unwrap();
        let env = pinned_env(&root);
        let last = |k: &str| env.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(last("CARGO_INCREMENTAL"), Some("1"));
        let own = if cfg!(target_os = "macos") { "mac-cc" } else { "linux-cc" };
        assert_eq!(last("CC"), Some(own));
        assert_eq!(last("SDKROOT"), cfg!(target_os = "macos").then_some("sdk"));
        assert!(!env.iter().any(|(n, _)| n == "macos" || n == "linux"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod other_dir_tests {
    use super::*;

    #[test]
    fn cargo_listing_wrappers_have_separate_private_folders() {
        use std::os::unix::fs::PermissionsExt;
        let first = no_compile_wrapper().unwrap();
        let second = no_compile_wrapper().unwrap();
        assert_ne!(first.path, second.path);
        assert_eq!(std::fs::metadata(&first.dir).unwrap().permissions().mode() & 0o077, 0);
        assert_eq!(std::fs::metadata(&first.path).unwrap().permissions().mode() & 0o077, 0);
        let dir = first.dir.clone();
        drop(first);
        assert!(!dir.exists());
    }

    #[test]
    fn a_partial_listing_refuses_target_and_profile_paths() {
        let target = Path::new("/tmp/example-target");
        assert!(profile_folder(target, &["build".into(), "--target=../../outside".into()]).is_err());
        assert!(profile_folder(target, &["build".into(), "--profile=../outside".into()]).is_err());
        assert_eq!(
            profile_folder(target, &["build".into(), "--target=x86_64-unknown-linux-gnu".into()]).unwrap(),
            target.join("x86_64-unknown-linux-gnu/debug")
        );
    }

    #[test]
    fn cargo_output_read_errors_are_not_treated_as_end_of_file() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("broken pipe"))
            }
        }
        impl std::io::BufRead for Broken {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Err(std::io::Error::other("broken pipe"))
            }
            fn consume(&mut self, _: usize) {}
        }
        assert!(cargo_lines(Broken, |_| {}).is_err());
    }

    #[test]
    fn listing_refuses_commands_that_can_run_project_programs() {
        let args = |items: &[&str]| items.iter().map(|item| (*item).to_string()).collect::<Vec<_>>();
        let test = listing(&args(&["test", "--workspace"])).unwrap();
        assert!(test.contains(&"--no-run".to_string()));
        assert!(listing(&args(&["test", "--doc"])).is_err());
        assert!(listing(&args(&["run"])).is_err());
    }

    #[test]
    fn an_object_entry_of_sweep_is_a_target_folder_of_its_own() {
        let cfg = serde_json::json!({"sweep": [
            ["build", "--workspace"],
            {"target_dir": "provider-contract-compile", "args": ["check", "--offline", "-p", "studio-runtime-schema"], "env": {"RUSTFLAGS": ""}}
        ]});
        assert_eq!(command_list(&cfg, "sweep").unwrap(), vec![vec!["build".to_string(), "--workspace".to_string()]]);
        let other = other_dirs(&cfg).unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].dir, "provider-contract-compile");
        assert_eq!(other[0].env, vec![("RUSTFLAGS".to_string(), String::new())]);
        for bad in ["", "/abs", "a/../b", "."] {
            let cfg = serde_json::json!({"sweep": [{"target_dir": bad, "args": []}]});
            assert!(other_dirs(&cfg).is_err(), "{bad:?} is refused");
        }
        // The prune keeps the folder of an entry, however old it is.
        let target = std::env::temp_dir().join(format!("layr-other-dir-{}", std::process::id()));
        std::fs::create_dir_all(target.join("provider-contract-compile/debug")).unwrap();
        std::fs::create_dir_all(target.join("old-unlisted")).unwrap();
        let later = std::time::SystemTime::now() + UNLISTED_AGE * 2;
        let stale = stale_unlisted_but(&target, &[], &other, later).ok();
        assert_eq!(stale, Some(vec![target.join("old-unlisted")]));
        std::fs::remove_dir_all(&target).unwrap();
    }
}
