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
            && (unsafe { libc::kill(pid as i32, 0) } == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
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
    if !process_exists(st.pid)
        || !load_host_state(home).is_some_and(|s| s.pid == st.pid && s.control_addr == st.control_addr)
    {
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
        if std::mem::take(&mut skip_next) { continue; }
        if arg.to_str() == Some("--replace-pid") { skip_next = true; continue; }
        if arg.to_str().is_some_and(|s| s.starts_with("--replace-pid=")) { continue; }
        out.push(arg.clone());
    }
    out
}

/// Replace the running daemon process image in-place after all locks and listeners are dropped.
pub(super) fn exec_in_place(exe: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        Err(Command::new(exe).args(restart_args(&raw_args)).exec()).with_context(|| format!("re-execing updated layr binary {}", exe.display()))
    }
    #[cfg(not(unix))]
    { let _ = exe; Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::restart_args;
    use std::ffi::OsString;

    #[test]
    fn restart_args_strips_replace_pid_forms() {
        let input: Vec<OsString> = [
            "--home", "/tmp/h", "daemon", "start", "--replace-pid", "1234",
            "--listen", "0.0.0.0:7420", "--replace-pid=5678", "--autoupdate",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        let expected: Vec<OsString> = [
            "--home", "/tmp/h", "daemon", "start", "--listen", "0.0.0.0:7420", "--autoupdate",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(restart_args(&input), expected);
    }
}
