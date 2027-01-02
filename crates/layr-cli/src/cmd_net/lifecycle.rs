//! Exactly one process owns the peer listener, the compiler socket and background sync.
//! A replacement publishes its VFS endpoint first and waits for that owner
//! to finish serving its remaining lines. At most one replacement may wait.
use super::*;
use crate::context::open_lock_file;
use layr_objects::fsutil::layr_self_cmd;
#[cfg(unix)]
use layr_objects::fsutil::user_exec_cmd;
#[cfg(target_os = "macos")]
use layr_objects::fsutil::{LocalTool, local_tool_cmd};
#[cfg(unix)]
use std::io::Write;
#[cfg(any(unix, test))]
use std::{ffi::OsString, mem};
use std::{
    fs::{File, TryLockError},
    io,
    process::{self, Stdio},
    thread,
};

const OWNER: &str = "host.lock";
const NEXT: &str = "host.next.lock";

fn open_lock(home: &Path, name: &str) -> Result<File> {
    Ok(open_lock_file(&home.join(name))?)
}

fn is_locked(file: &File) -> bool {
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

#[cfg(not(unix))]
fn pid_path(home: &Path, name: &str) -> PathBuf {
    home.join(format!("{}.pid", name.strip_suffix(".lock").unwrap_or(name)))
}

#[cfg(unix)]
fn read_owner_pid(home: &Path, name: &str) -> Result<String> {
    Ok(fs::read_to_string(home.join(name))?)
}

#[cfg(not(unix))]
fn read_owner_pid(home: &Path, name: &str) -> Result<String> {
    Ok(layr_objects::fsutil::opt_io(fs::read_to_string(pid_path(home, name)))?.unwrap_or_default())
}

#[cfg(unix)]
fn write_owner_pid(_home: &Path, _name: &str, mut file: &File) -> Result<()> {
    file.set_len(0)?;
    write!(file, "{}", process::id())?;
    Ok(())
}

#[cfg(not(unix))]
fn write_owner_pid(home: &Path, name: &str, _file: &File) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(&pid_path(home, name), process::id().to_string().as_bytes(), "host-pid", None, false)
}

#[cfg(unix)]
fn clear_owner_pid(_home: &Path, _name: &str, file: &File) -> Result<()> {
    Ok(file.set_len(0)?)
}

#[cfg(not(unix))]
fn clear_owner_pid(home: &Path, name: &str, _file: &File) -> Result<()> {
    layr_objects::fsutil::opt_io(fs::remove_file(pid_path(home, name)))?;
    Ok(())
}

fn holds_lock(home: &Path, name: &str, file: &File, pid: u32) -> Result<bool> {
    Ok(is_locked(file) && read_owner_pid(home, name)? == pid.to_string())
}

pub(super) fn state_matches(home: &Path, st: &HostStateFile) -> bool {
    load_host_state(home).is_some_and(|s| s.pid == st.pid && s.control_addr == st.control_addr)
}

#[cfg(windows)]
pub(super) fn stop_signal_path(home: &Path, pid: u32) -> PathBuf {
    home.join(format!("host.stop.{pid}"))
}

pub(super) struct Lease {
    home: PathBuf,
    owner: File,
    waiting: Option<File>,
    pub previous: Option<Box<HostStateFile>>,
}

impl Lease {
    // Drop this only after runtime teardown, including compiler socket cleanup.
    pub fn claim(home: &Path, replace_pid: Option<u32>) -> Result<Self> {
        let next = open_lock(home, NEXT)?;
        next.try_lock().context("a daemon handoff is already in progress")?;
        let owner = open_lock(home, OWNER)?;
        let lease = if let Some(pid) = replace_pid {
            let previous = verified_host(home)?;
            if previous.pid != pid || !holds_lock(home, OWNER, &owner, pid)? {
                bail!("daemon changed before restart");
            }
            write_owner_pid(home, NEXT, &next)?;
            Self { home: home.to_path_buf(), owner, waiting: Some(next), previous: Some(Box::new(previous)) }
        } else {
            owner.try_lock().context("a Layr daemon already owns this home")?;
            if let Some(st) = load_host_state(home)
                && st.version.is_none()
                && process_exists(st.pid)
            {
                bail!("an older daemon may still own this home (pid {}), stop it before starting a new daemon", st.pid);
            }
            write_owner_pid(home, OWNER, &owner)?;
            Self { home: home.to_path_buf(), owner, waiting: None, previous: None }
        };
        #[cfg(windows)]
        let _ = fs::remove_file(stop_signal_path(home, process::id()));
        Ok(lease)
    }

    pub async fn wait_for_owner(&self) -> Result<()> {
        loop {
            match self.owner.try_lock() {
                Ok(()) => return write_owner_pid(&self.home, OWNER, &self.owner),
                Err(TryLockError::WouldBlock) => sleep(Duration::from_millis(100)).await,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Serialize shutdown with publication and the decision to retire. An
    /// empty lock record means its holder has committed to exit. Keep the
    /// actual lease through unmount and runtime teardown.
    pub fn begin_shutdown(&self, home: &Path) -> Result<()> {
        let gate = host_vfs::mount_gate(home)?;
        gate.lock()?;
        if let Some(next) = &self.waiting {
            clear_owner_pid(home, NEXT, next)?;
            match self.owner.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    // A live predecessor alone must reclaim discovery, after
                    // NEXT releases and it has recovered the successor's lines.
                    if !read_owner_pid(home, OWNER)?.is_empty() {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            clear_owner_pid(home, OWNER, &self.owner)?;
        }
        clear_owned_state(home);
        Ok(())
    }

    pub fn activated(&mut self) {
        self.waiting = None;
    }
}

fn verified_host(home: &Path) -> Result<HostStateFile> {
    let st = load_host_state(home).context("no running local daemon to restart")?;
    if let Some(old) = &st.predecessor {
        bail!("restart deferred while previous daemon {} drains its mounts, see 'layr daemon status'", old.pid);
    }
    let live = health_at(&st).context("cannot verify running local daemon, leaving it untouched")?;
    if live.version.is_none() || st.version.is_none() {
        bail!("older daemon does not support safe restart, leaving it untouched");
    }
    Ok(st)
}

/// Keep serving live lines if discovery or locking temporarily fails.
pub(super) async fn retire_when_idle(state: &VfsHostState, lease: &Lease) -> File {
    loop {
        sleep(Duration::from_millis(250)).await;
        match check_handoff(state, lease) {
            Ok(Some(gate)) => return gate,
            Ok(None) => {}
            Err(e) => {
                eprintln!("layr daemon: handoff check failed, retrying: {e:#}");
                sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn check_handoff(state: &VfsHostState, lease: &Lease) -> Result<Option<File>> {
    let Some(st) = load_host_state(&state.home) else {
        return Ok(None);
    };
    let Some(mut old) = st.predecessor.clone().filter(|s| s.pid == process::id()) else {
        return Ok(None);
    };
    let next = open_lock(&state.home, NEXT)?;
    match next.try_lock() {
        Ok(()) => {
            // Both SIGTERM and a crash release NEXT only after the successor
            // has stopped serving its files. Replay before publishing the old
            // endpoint, so discovery never reports an incomplete set of lines.
            old.recovery_errors = host_vfs::recovery::recover(state);
            if state_matches(&state.home, &st) {
                save_host_state(&state.home, &old)?;
            }
        }
        Err(TryLockError::WouldBlock) => {
            if state.hub.list_mounted().is_empty() {
                let gate = host_vfs::mount_gate(&state.home)?;
                match gate.try_lock() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
                if state.hub.list_mounted().is_empty() && holds_lock(&state.home, NEXT, &next, st.pid)? {
                    clear_owner_pid(&state.home, OWNER, &lease.owner)?;
                    return Ok(Some(gate));
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(None)
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    (2..=i32::MAX as u32).contains(&pid)
        && (unsafe { libc::kill(pid as i32, 0) } == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use std::ffi::c_void;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_ACCESS_DENIED: u32 = 5;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn GetExitCodeProcess(proc_h: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(h: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }
    if pid == 0 {
        return false;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut code = 0u32;
    let alive = unsafe { GetExitCodeProcess(h, &mut code) } != 0 && code == STILL_ACTIVE;
    unsafe { CloseHandle(h) };
    alive
}

#[cfg(not(any(unix, windows)))]
fn process_exists(_pid: u32) -> bool {
    false
}

pub(super) fn clear_owned_state(home: &Path) {
    if load_host_state(home).is_some_and(|st| st.pid == process::id()) {
        let _ = fs::remove_file(home.join("host.json"));
    }
}

pub(super) fn owner_alive(home: &Path, st: &HostStateFile) -> bool {
    let lock = if st.predecessor.is_some() { NEXT } else { OWNER };
    open_lock(home, lock).and_then(|f| holds_lock(home, lock, &f, st.pid)).unwrap_or(false) && process_exists(st.pid)
}

pub(super) fn stop(home: &Path, st: &HostStateFile) -> Result<()> {
    let lock = if st.predecessor.is_some() { NEXT } else { OWNER };
    let owner = open_lock(home, lock)?;
    let legacy = st.version.is_none();
    if !legacy && !holds_lock(home, lock, &owner, st.pid)? {
        if !process_exists(st.pid) {
            bail!("daemon pid {} is no longer running (stale host.json); run `layr daemon start` to replace it", st.pid);
        }
        bail!("cannot verify daemon ownership (pid {}), leaving it untouched", st.pid);
    }
    if (legacy || st.vfs_backend != "peer-only") && health_at(st).is_none() {
        bail!("cannot verify running local daemon (pid {}), leaving it untouched", st.pid);
    }
    if !process_exists(st.pid) || !state_matches(home, st) {
        bail!("daemon changed before shutdown, leaving it untouched");
    }
    #[cfg(unix)]
    if unsafe { libc::kill(st.pid as i32, libc::SIGTERM) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    #[cfg(windows)]
    let stop_file = {
        let p = stop_signal_path(home, st.pid);
        if let Err(e) = fs::OpenOptions::new().create_new(true).write(true).open(&p)
            && (e.kind() != io::ErrorKind::AlreadyExists || fs::symlink_metadata(&p)?.file_type().is_symlink())
        {
            return Err(e.into());
        }
        p
    };
    #[cfg(any(unix, windows))]
    {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if load_host_state(home).is_none_or(|s| s.pid != st.pid) && (legacy || owner.try_lock().is_ok()) {
                #[cfg(windows)]
                let _ = fs::remove_file(&stop_file);
                if let Some(old) = &st.predecessor
                    && load_host_state(home).is_some_and(|s| s.pid == old.pid)
                {
                    return stop(home, old);
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                #[cfg(windows)]
                let _ = fs::remove_file(&stop_file);
                bail!("timed out waiting for daemon {} to stop", st.pid);
            }
            thread::sleep(Duration::from_millis(40));
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (home, owner, legacy);
        bail!("stopping daemon pid {} is unsupported on this OS", st.pid);
    }
}

pub fn restart(ctx: &CliCtx) -> Result<()> {
    let st = verified_host(&ctx.home)?;
    let mut command = layr_self_cmd()?;
    command
        .current_dir(&ctx.home)
        .arg("--home")
        .arg(&ctx.home)
        .args(["daemon", "start", "--role", "local", "--listen", &st.listen_addr])
        .arg("--replace-pid")
        .arg(st.pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("LAYR_AUTOUPDATE");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if let Some(seconds) = st.autoupdate_interval_secs {
        command.arg("--autoupdate").arg("--autoupdate-interval-secs").arg(seconds.to_string());
    }
    let mut child = command.spawn().context("starting replacement local daemon")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(code) = child.try_wait()? {
            bail!("replacement daemon exited before becoming ready ({code})");
        }
        if let Some(next) = load_host_state(&ctx.home)
            && next.pid == child.id()
            && (next.predecessor.is_none() || health_at(&st).is_some_and(|h| !h.mounted_lines.is_empty()))
            && health_at(&next).is_some()
        {
            return super::cmd_host_status(ctx);
        }
        if Instant::now() >= deadline {
            bail!("replacement daemon {} did not report ready yet, check 'layr daemon status'", child.id());
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// Strip one-shot handoff flags (`--replace-pid`) before re-execing an updated daemon.
#[cfg(any(unix, test))]
pub(super) fn restart_args(args: &[OsString]) -> Vec<OsString> {
    let (mut out, mut skip_next) = (Vec::with_capacity(args.len()), false);
    for arg in args {
        if mem::take(&mut skip_next) {
            continue;
        }
        if arg.to_str() == Some("--replace-pid") {
            skip_next = true;
            continue;
        }
        if arg.to_str().is_some_and(|s| s.starts_with("--replace-pid=")) {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

#[cfg(any(target_os = "macos", test))]
mod launchd {
    use super::*;

    /// True when `launchctl print` output shows a stale LWCR or exit 78 spawn failure.
    pub(crate) fn launchd_needs_lwcr_reload(print_output: &str) -> bool {
        print_output.contains("needs LWCR update")
            || (print_output.contains("job state = spawn failed") && print_output.contains("last exit code = 78"))
    }

    /// True when `launchctl print` output reports the LaunchAgent as currently running.
    pub(crate) fn launchd_job_is_running(print_output: &str) -> bool {
        print_output.lines().any(|line| matches!(line.trim(), "state = running" | "job state = running"))
    }

    /// Extract the active `pid` from `launchctl print` output, if present.
    pub(crate) fn launchd_job_pid(print_output: &str) -> Option<u32> {
        print_output.lines().find_map(|line| line.trim().strip_prefix("pid = ")?.trim().parse::<u32>().ok())
    }

    /// POSIX single-quote escaping for shell commands printed in recovery hints.
    pub(crate) fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    /// Extract `(Label, executable)` from JSON produced by `plutil -convert json -o - <plist>`.
    /// Per `launchd.plist(5)`, `Program` takes precedence over `ProgramArguments[0]`.
    pub(crate) fn launch_agent_program(plist_json: &Value) -> Option<(String, PathBuf)> {
        let label = plist_json["Label"].as_str()?.trim();
        let program =
            plist_json["Program"].as_str().or_else(|| plist_json["ProgramArguments"].as_array()?.first()?.as_str())?.trim();
        (!label.is_empty() && !program.is_empty()).then(|| (label.to_owned(), PathBuf::from(program)))
    }

    /// Extract the Layr home configured for a LaunchAgent (`--home <dir>` or `LAYR_HOME`).
    pub(crate) fn launch_agent_home(plist_json: &Value) -> Option<PathBuf> {
        let trim_ne = |s: &str| {
            let t = s.trim();
            (!t.is_empty()).then(|| PathBuf::from(t))
        };
        if let Some(arr) = plist_json["ProgramArguments"].as_array() {
            let mut iter = arr.iter().filter_map(Value::as_str);
            while let Some(arg) = iter.next() {
                let raw = if arg == "--home" { iter.next() } else { arg.strip_prefix("--home=") };
                if let Some(dir) = raw.and_then(trim_ne) {
                    return Some(dir);
                }
            }
        }
        plist_json["EnvironmentVariables"]["LAYR_HOME"].as_str().and_then(trim_ne)
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) use launchd::*;

#[cfg(target_os = "macos")]
fn same_executable(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

#[cfg(target_os = "macos")]
fn launchctl_print(uid: u32, label: &str) -> Option<String> {
    let out = local_tool_cmd(LocalTool::Launchctl).args(["print", &format!("gui/{uid}/{label}")]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn launchctl_reload(uid: u32, label: &str, plist: &Path) -> bool {
    let _ = local_tool_cmd(LocalTool::Launchctl).args(["bootout", &format!("gui/{uid}/{label}")]).status();
    let domain = format!("gui/{uid}");
    let mut bootstrapped = false;
    for _ in 0..5 {
        thread::sleep(Duration::from_millis(250));
        if local_tool_cmd(LocalTool::Launchctl).arg("bootstrap").arg(&domain).arg(plist).status().is_ok_and(|s| s.success()) {
            bootstrapped = true;
            break;
        }
    }
    if !bootstrapped {
        return false;
    }
    for _ in 0..4 {
        thread::sleep(Duration::from_millis(250));
        if let Some(post) = launchctl_print(uid, label) {
            return !launchd_needs_lwcr_reload(&post);
        }
    }
    false
}

/// Reload macOS user LaunchAgents targeting `exe_path` when `launchd` reports stale LWCR.
#[cfg(target_os = "macos")]
pub(crate) fn heal_macos_launch_agents_after_update(default_home: &Path, exe_path: &Path) -> Vec<String> {
    let Ok(home_dir) = env::var("HOME") else {
        return vec![];
    };
    let agents_dir = PathBuf::from(home_dir).join("Library/LaunchAgents");
    let Ok(entries) = fs::read_dir(&agents_dir) else {
        return vec![];
    };
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let uid = unsafe { libc::geteuid() };
    let self_label = env::var("XPC_SERVICE_NAME").ok();
    let mut reloaded = vec![];
    for entry in entries.flatten() {
        let plist = entry.path();
        if plist.extension().and_then(|e| e.to_str()) != Some("plist") {
            continue;
        }
        let Ok(out) = local_tool_cmd(LocalTool::Plutil).args(["-convert", "json", "-o", "-"]).arg(&plist).output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(json) = serde_json::from_slice::<Value>(&out.stdout) else {
            continue;
        };
        let Some((label, program)) = launch_agent_program(&json) else {
            continue;
        };
        if self_label.as_deref() == Some(label.as_str()) || !same_executable(&program, exe_path) {
            continue;
        }
        let Some(info) = launchctl_print(uid, &label) else {
            continue;
        };
        if !launchd_needs_lwcr_reload(&info) {
            continue;
        }
        let reload_cmd = format!(
            "launchctl bootout {} && launchctl bootstrap gui/{uid} {}",
            shell_quote(&format!("gui/{uid}/{label}")),
            shell_quote(&plist.display().to_string())
        );
        if launchd_job_is_running(&info) {
            let agent_home = launch_agent_home(&json).unwrap_or_else(|| default_home.to_path_buf());
            let idle = launchd_job_pid(&info).is_some_and(|pid| {
                load_host_state(&agent_home).is_some_and(|st| {
                    st.pid == pid
                        && st.predecessor.is_none()
                        && health_at(&st).is_some_and(|h| h.pid == pid && h.mounted_lines.is_empty())
                })
            });
            if !idle {
                eprintln!("layr: launchd agent '{label}' needs LWCR reload once active mounts close: {reload_cmd}");
                continue;
            }
        }
        if launchctl_reload(uid, &label, &plist) {
            reloaded.push(label);
        } else {
            eprintln!("layr: failed to reload launchd agent '{label}'; run: {reload_cmd}");
        }
    }
    reloaded.sort();
    reloaded
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn heal_macos_launch_agents_after_update(_default_home: &Path, _exe_path: &Path) -> Vec<String> {
    vec![]
}

/// Replace the running daemon process image in-place after all locks and listeners are dropped.
pub(super) fn exec_in_place(exe: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Ok(label) = env::var("XPC_SERVICE_NAME")
        && !label.is_empty()
        && label != "0"
    {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        if let Some(info) = launchctl_print(uid, &label)
            && launchd_needs_lwcr_reload(&info)
        {
            let quoted_target = shell_quote(&format!("gui/{uid}/{label}"));
            let plist_hint = env::var("HOME")
                .map(|h| shell_quote(&format!("{h}/Library/LaunchAgents/{label}.plist")))
                .unwrap_or_else(|_| format!("~/{}", shell_quote(&format!("Library/LaunchAgents/{label}.plist"))));
            eprintln!(
                "[layr host] launchd job '{label}' reports stale LWCR; if launchd fails to respawn later, run: launchctl bootout {quoted_target} && launchctl bootstrap gui/{uid} {plist_hint}"
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let raw_args: Vec<_> = env::args_os().skip(1).collect();
        #[expect(clippy::disallowed_methods)]
        Err(user_exec_cmd(exe).args(restart_args(&raw_args)).exec())
            .with_context(|| format!("re-execing updated layr binary {}", exe.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = exe;
        bail!("in-place daemon re-exec is unsupported on this OS");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        launch_agent_home, launch_agent_program, launchd_job_is_running, launchd_job_pid, launchd_needs_lwcr_reload,
        process_exists, restart_args, shell_quote,
    };
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::process;

    #[test]
    fn restart_args_strips_replace_pid_forms() {
        let input: Vec<OsString> = [
            "--home",
            "/tmp/h",
            "daemon",
            "start",
            "--replace-pid",
            "1234",
            "--listen",
            "0.0.0.0:7420",
            "--replace-pid=5678",
            "--autoupdate",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let expected: Vec<OsString> = ["--home", "/tmp/h", "daemon", "start", "--listen", "0.0.0.0:7420", "--autoupdate"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(restart_args(&input), expected);
    }

    #[test]
    fn launchd_print_parsers_detect_lwcr_failure_and_running_state() {
        let failed = "\
\tstate = spawn scheduled
\truns = 21
\tlast exit code = 78: EX_CONFIG
\tjob state = spawn failed
\tproperties = keepalive | runatload | inferred program | needs LWCR update | managed LWCR | has LWCR
";
        assert!(launchd_needs_lwcr_reload(failed));
        assert!(!launchd_job_is_running(failed));
        assert_eq!(launchd_job_pid(failed), None);

        let ex_config_only = "\
\tstate = spawn scheduled
\tlast exit code = 78: EX_CONFIG
\tjob state = spawn failed
";
        assert!(launchd_needs_lwcr_reload(ex_config_only));

        let healthy = "\
\tstate = running
\tpid = 7897
\tlast exit code = (never exited)
\tjob state = running
\tproperties = keepalive | runatload | inferred program
";
        assert!(!launchd_needs_lwcr_reload(healthy));
        assert!(launchd_job_is_running(healthy));
        assert_eq!(launchd_job_pid(healthy), Some(7897));

        let other_exit = "\
\tstate = not running
\tlast exit code = 1
\tjob state = exited
";
        assert!(!launchd_needs_lwcr_reload(other_exit));
        assert!(!launchd_job_is_running(other_exit));
    }

    #[test]
    fn launch_agent_json_extracts_label_program_and_home() {
        let plist = serde_json::json!({
            "Label": "ws.layr.daemon",
            "ProgramArguments": ["/Users/igor/.local/bin/layr", "--home", "/Users/igor/.layr", "daemon", "start"],
            "EnvironmentVariables": { "LAYR_HOME": "/Users/igor/.layr-env" }
        });
        assert_eq!(launch_agent_program(&plist), Some(("ws.layr.daemon".into(), PathBuf::from("/Users/igor/.local/bin/layr"))));
        assert_eq!(launch_agent_home(&plist), Some(PathBuf::from("/Users/igor/.layr")));

        let both = serde_json::json!({
            "Label": "ws.layr.both",
            "Program": "/usr/local/bin/layr",
            "ProgramArguments": ["layr-argv0", "--home", "/srv/layr-arg"]
        });
        assert_eq!(launch_agent_program(&both), Some(("ws.layr.both".into(), PathBuf::from("/usr/local/bin/layr"))));

        let env_only = serde_json::json!({
            "Label": "ws.layr.env",
            "Program": "/usr/local/bin/layr",
            "EnvironmentVariables": { "LAYR_HOME": "/srv/layr" }
        });
        assert_eq!(launch_agent_program(&env_only), Some(("ws.layr.env".into(), PathBuf::from("/usr/local/bin/layr"))));
        assert_eq!(launch_agent_home(&env_only), Some(PathBuf::from("/srv/layr")));

        let eq_flag = serde_json::json!({
            "Label": "ws.layr.eq",
            "ProgramArguments": ["/usr/local/bin/layr", "--home=/tmp/custom"]
        });
        assert_eq!(launch_agent_home(&eq_flag), Some(PathBuf::from("/tmp/custom")));
        assert_eq!(launch_agent_program(&serde_json::json!({"Label": ""})), None);
        assert_eq!(shell_quote("/Users/a b/c'd.plist"), "'/Users/a b/c'\\''d.plist'");
    }

    #[test]
    fn process_exists_checks_self_and_invalid_pids() {
        assert!(process_exists(process::id()));
        assert!(!process_exists(0));
        assert!(!process_exists(u32::MAX));
    }

    #[test]
    fn lease_holds_lock_and_owner_alive_while_locked() {
        let home = std::env::temp_dir().join(format!("layr-lease-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&home).unwrap();
        let lease = super::Lease::claim(&home, None).unwrap();
        let st = crate::host_vfs::HostStateFile::for_this_process("127.0.0.1:0".into(), String::new(), "peer-only".into());
        let owner = super::open_lock(&home, super::OWNER).unwrap();
        assert!(super::holds_lock(&home, super::OWNER, &owner, process::id()).unwrap());
        assert!(super::owner_alive(&home, &st));
        lease.begin_shutdown(&home).unwrap();
        assert!(!super::owner_alive(&home, &st));
        drop(owner);
        drop(lease);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
