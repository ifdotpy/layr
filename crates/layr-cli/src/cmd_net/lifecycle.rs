//! Exactly one process owns the peer listener, the compiler socket and background sync.
//! A replacement publishes its VFS endpoint first and waits for that owner
//! to finish serving its remaining lines. At most one replacement may wait.
use super::*;
use anyhow::Context;
use std::io::Write;
use std::process::{Command, Stdio};

const OWNER: &str = "host.lock";
const NEXT: &str = "host.next.lock";

fn open_lock(home: &Path, name: &str) -> Result<fs::File> {
    Ok(fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(home.join(name))?)
}

fn mark_owner(mut file: &fs::File) -> Result<()> {
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    Ok(())
}

pub(super) struct Lease {
    owner: fs::File,
    waiting: Option<fs::File>,
    pub previous: Option<Box<HostStateFile>>,
}

impl Lease {
    // Drop this only after runtime teardown, including compiler socket cleanup.
    pub fn claim(home: &Path, replace_pid: Option<u32>) -> Result<Self> {
        let next = open_lock(home, NEXT)?;
        next.try_lock().context("a daemon handoff is already in progress")?;
        let owner = open_lock(home, OWNER)?;
        if let Some(pid) = replace_pid {
            let previous = verified_host(home)?;
            if previous.pid != pid
                || !matches!(owner.try_lock(), Err(fs::TryLockError::WouldBlock))
                || fs::read_to_string(home.join(OWNER))? != pid.to_string()
            {
                bail!("daemon changed before restart");
            }
            mark_owner(&next)?;
            Ok(Self { owner, waiting: Some(next), previous: Some(Box::new(previous)) })
        } else {
            owner.try_lock().context("a Layr daemon already owns this home")?;
            if let Some(st) = load_host_state(home)
                && st.version.is_none()
                && process_exists(st.pid)
            {
                bail!("an older daemon may still own this home (pid {}), stop it before starting a new daemon", st.pid);
            }
            mark_owner(&owner)?;
            Ok(Self { owner, waiting: None, previous: None })
        }
    }

    pub async fn wait_for_owner(&self) -> Result<()> {
        loop {
            match self.owner.try_lock() {
                Ok(()) => return mark_owner(&self.owner),
                Err(fs::TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Serialize shutdown with publication and the decision to retire. An
    /// empty lock record means its holder has committed to exit. Keep the
    /// actual lease through unmount and runtime teardown.
    pub fn begin_shutdown(&self, home: &Path) -> Result<()> {
        let gate = crate::host_vfs::mount_gate(home)?;
        gate.lock()?;
        if let Some(next) = &self.waiting {
            next.set_len(0)?;
            match self.owner.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    // A live predecessor alone must reclaim discovery, after
                    // NEXT releases and it has recovered the successor's lines.
                    if !fs::read_to_string(home.join(OWNER))?.is_empty() {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            self.owner.set_len(0)?;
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
pub(super) async fn retire_when_idle(state: &VfsHostState, lease: &Lease) -> fs::File {
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match check_handoff(state, lease) {
            Ok(Some(gate)) => return gate,
            Ok(None) => {}
            Err(e) => {
                eprintln!("layr daemon: handoff check failed, retrying: {e:#}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

fn check_handoff(state: &VfsHostState, lease: &Lease) -> Result<Option<fs::File>> {
    let Some(st) = load_host_state(&state.home) else {
        return Ok(None);
    };
    let Some(mut old) = st.predecessor.filter(|s| s.pid == std::process::id()) else {
        return Ok(None);
    };
    let next = open_lock(&state.home, NEXT)?;
    match next.try_lock() {
        Ok(()) => {
            // Both SIGTERM and a crash release NEXT only after the successor
            // has stopped serving its files. Replay before publishing the old
            // endpoint, so discovery never reports an incomplete set of lines.
            old.recovery_errors = crate::host_vfs::recovery::recover(state);
            if load_host_state(&state.home).is_some_and(|s| s.pid == st.pid && s.control_addr == st.control_addr) {
                save_host_state(&state.home, &old)?;
            }
        }
        Err(fs::TryLockError::WouldBlock) => {
            if state.hub.list_mounted().is_empty() {
                let gate = crate::host_vfs::mount_gate(&state.home)?;
                match gate.try_lock() {
                    Ok(()) => {}
                    Err(fs::TryLockError::WouldBlock) => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
                if state.hub.list_mounted().is_empty()
                    && fs::read_to_string(state.home.join(NEXT))? == st.pid.to_string()
                    && matches!(next.try_lock(), Err(fs::TryLockError::WouldBlock))
                {
                    lease.owner.set_len(0)?;
                    return Ok(Some(gate));
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    Ok(None)
}

fn process_exists(pid: u32) -> bool {
    #[cfg(unix)]
    {
        (2..=i32::MAX as u32).contains(&pid)
            && (unsafe { libc::kill(pid as i32, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

pub(super) fn clear_owned_state(home: &Path) {
    if load_host_state(home).is_some_and(|st| st.pid == std::process::id()) {
        let _ = fs::remove_file(home.join("host.json"));
    }
}

pub(super) fn owner_alive(home: &Path, st: &HostStateFile) -> bool {
    let lock = if st.predecessor.is_some() { NEXT } else { OWNER };
    open_lock(home, lock).ok().is_some_and(|f| matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)))
        && fs::read_to_string(home.join(lock)).ok().as_deref() == Some(st.pid.to_string().as_str())
        && process_exists(st.pid)
}

pub(super) fn stop(home: &Path, st: &HostStateFile) -> Result<()> {
    let lock = if st.predecessor.is_some() { NEXT } else { OWNER };
    let owner = open_lock(home, lock)?;
    let legacy = st.version.is_none();
    if !legacy
        && (!matches!(owner.try_lock(), Err(fs::TryLockError::WouldBlock))
            || fs::read_to_string(home.join(lock))? != st.pid.to_string())
    {
        if !process_exists(st.pid) {
            bail!("daemon pid {} is no longer running (stale host.json); run `layr daemon start` to replace it", st.pid);
        }
        bail!("cannot verify daemon ownership (pid {}), leaving it untouched", st.pid);
    }
    if (legacy || st.vfs_backend != "peer-only") && health_at(st).is_none() {
        bail!("cannot verify running local daemon (pid {}), leaving it untouched", st.pid);
    }
    if !process_exists(st.pid) || !load_host_state(home).is_some_and(|s| s.pid == st.pid && s.control_addr == st.control_addr) {
        bail!("daemon changed before shutdown, leaving it untouched");
    }
    #[cfg(unix)]
    if unsafe { libc::kill(st.pid as i32, libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    #[cfg(not(unix))]
    bail!("daemon stop is unsupported on this platform");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if load_host_state(home).is_none_or(|s| s.pid != st.pid) && (legacy || owner.try_lock().is_ok()) {
            if let Some(old) = &st.predecessor
                && load_host_state(home).is_some_and(|s| s.pid == old.pid)
            {
                return stop(home, old);
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for daemon {} to stop", st.pid);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

pub fn restart(ctx: &CliCtx) -> Result<()> {
    let st = verified_host(&ctx.home)?;
    let mut command = Command::new(std::env::current_exe()?);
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
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Strip one-shot handoff flags (`--replace-pid`) before re-execing an updated daemon.
pub(super) fn restart_args(args: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    let (mut out, mut skip_next) = (Vec::with_capacity(args.len()), false);
    for arg in args {
        if std::mem::take(&mut skip_next) {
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

/// True when `launchctl print` output shows a stale LWCR or exit 78 spawn failure.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launchd_needs_lwcr_reload(print_output: &str) -> bool {
    print_output.contains("needs LWCR update")
        || (print_output.contains("job state = spawn failed") && print_output.contains("last exit code = 78"))
}

/// True when `launchctl print` output reports the LaunchAgent as currently running.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launchd_job_is_running(print_output: &str) -> bool {
    print_output.lines().any(|line| matches!(line.trim(), "state = running" | "job state = running"))
}

/// Extract the active `pid` from `launchctl print` output, if present.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launchd_job_pid(print_output: &str) -> Option<u32> {
    print_output.lines().find_map(|line| line.trim().strip_prefix("pid = ")?.trim().parse::<u32>().ok())
}

/// POSIX single-quote escaping for shell commands printed in recovery hints.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Extract `(Label, executable)` from JSON produced by `plutil -convert json -o - <plist>`.
/// Per `launchd.plist(5)`, `Program` takes precedence over `ProgramArguments[0]`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launch_agent_program(plist_json: &serde_json::Value) -> Option<(String, PathBuf)> {
    let label = plist_json.get("Label")?.as_str()?.trim();
    if label.is_empty() {
        return None;
    }
    let program = plist_json
        .get("Program")
        .and_then(|v| v.as_str())
        .or_else(|| {
            plist_json.get("ProgramArguments").and_then(|v| v.as_array()).and_then(|arr| arr.first()).and_then(|v| v.as_str())
        })?
        .trim();
    (!program.is_empty()).then(|| (label.to_owned(), PathBuf::from(program)))
}

/// Extract the Layr home configured for a LaunchAgent (`--home <dir>` or `LAYR_HOME`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launch_agent_home(plist_json: &serde_json::Value) -> Option<PathBuf> {
    if let Some(arr) = plist_json.get("ProgramArguments").and_then(|v| v.as_array()) {
        let mut iter = arr.iter().filter_map(|v| v.as_str());
        while let Some(arg) = iter.next() {
            if arg == "--home"
                && let Some(dir) = iter.next().map(str::trim)
                && !dir.is_empty()
            {
                return Some(PathBuf::from(dir));
            }
            if let Some(dir) = arg.strip_prefix("--home=").map(str::trim)
                && !dir.is_empty()
            {
                return Some(PathBuf::from(dir));
            }
        }
    }
    plist_json
        .get("EnvironmentVariables")
        .and_then(|v| v.get("LAYR_HOME"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn same_executable(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

#[cfg(target_os = "macos")]
fn launchctl_print(uid: u32, label: &str) -> Option<String> {
    let out = Command::new("/bin/launchctl").args(["print", &format!("gui/{uid}/{label}")]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn launchctl_reload(uid: u32, label: &str, plist: &Path) -> bool {
    let _ = Command::new("/bin/launchctl").args(["bootout", &format!("gui/{uid}/{label}")]).status();
    let domain = format!("gui/{uid}");
    let mut bootstrapped = false;
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(250));
        if Command::new("/bin/launchctl").arg("bootstrap").arg(&domain).arg(plist).status().is_ok_and(|s| s.success()) {
            bootstrapped = true;
            break;
        }
    }
    if !bootstrapped {
        return false;
    }
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(250));
        if let Some(post) = launchctl_print(uid, label) {
            return !launchd_needs_lwcr_reload(&post);
        }
    }
    false
}

/// Reload macOS user LaunchAgents targeting `exe_path` when `launchd` reports stale LWCR.
#[cfg(target_os = "macos")]
pub(crate) fn heal_macos_launch_agents_after_update(default_home: &Path, exe_path: &Path) -> Vec<String> {
    let Ok(home_dir) = std::env::var("HOME") else {
        return Vec::new();
    };
    let agents_dir = PathBuf::from(home_dir).join("Library/LaunchAgents");
    let Ok(entries) = fs::read_dir(&agents_dir) else {
        return Vec::new();
    };
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let uid = unsafe { libc::geteuid() };
    let self_label = std::env::var("XPC_SERVICE_NAME").ok();
    let mut reloaded = Vec::new();
    for entry in entries.flatten() {
        let plist = entry.path();
        if plist.extension().and_then(|e| e.to_str()) != Some("plist") {
            continue;
        }
        let Ok(out) = Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-"]).arg(&plist).output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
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
        let quoted_target = shell_quote(&format!("gui/{uid}/{label}"));
        let quoted_plist = shell_quote(&plist.display().to_string());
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
                eprintln!(
                    "layr: launchd agent '{label}' needs LWCR reload once active mounts close: launchctl bootout {quoted_target} && launchctl bootstrap gui/{uid} {quoted_plist}"
                );
                continue;
            }
        }
        if launchctl_reload(uid, &label, &plist) {
            reloaded.push(label);
        } else {
            eprintln!(
                "layr: failed to reload launchd agent '{label}'; run: launchctl bootout {quoted_target} && launchctl bootstrap gui/{uid} {quoted_plist}"
            );
        }
    }
    reloaded.sort();
    reloaded
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn heal_macos_launch_agents_after_update(_default_home: &Path, _exe_path: &Path) -> Vec<String> {
    Vec::new()
}

/// Replace the running daemon process image in-place after all locks and listeners are dropped.
pub(super) fn exec_in_place(exe: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Ok(label) = std::env::var("XPC_SERVICE_NAME")
        && !label.is_empty()
        && label != "0"
    {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        if let Some(info) = launchctl_print(uid, &label)
            && launchd_needs_lwcr_reload(&info)
        {
            let quoted_target = shell_quote(&format!("gui/{uid}/{label}"));
            let plist_hint = std::env::var("HOME")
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
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        Err(Command::new(exe).args(restart_args(&raw_args)).exec())
            .with_context(|| format!("re-execing updated layr binary {}", exe.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = exe;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        launch_agent_home, launch_agent_program, launchd_job_is_running, launchd_job_pid, launchd_needs_lwcr_reload,
        restart_args, shell_quote,
    };
    use std::ffi::OsString;
    use std::path::PathBuf;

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
}
