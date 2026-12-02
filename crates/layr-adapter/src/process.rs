//! Process execution shared by core's worker host, the local retest host and the adapters: a deadline that stops the
//! command's processes, and output that a process outside the command cannot hold open.

use crate::{Cause, Host};
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[allow(clippy::disallowed_methods)]
fn local_command(program: &str) -> Command {
    Command::new(program)
}

/// Stops the child and its group if the child is the group leader.
pub fn kill_group(pid: u32) {
    // The group kill fails when the child is not a group leader; then the process alone is killed. A kill of a
    // process that already exited prints nothing.
    let group = local_command("kill").args(["-KILL", "--", &format!("-{pid}")]).stderr(Stdio::null()).status();
    if !group.is_ok_and(|s| s.success()) {
        let _ = local_command("kill").args(["-KILL", &pid.to_string()]).stderr(Stdio::null()).status();
    }
}

/// A command that ran and exited with a failure status: its stderr. `cause_of` tells it from a runner's failure.
#[derive(Debug)]
struct Exited(String);

impl std::fmt::Display for Exited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Exited {}

/// The cause of a command's error: the deadline is a timeout, another failure of the runner (no start, a signal) a
/// failed build, and a command that exited with a failure status `refused`.
pub fn cause_of(e: &io::Error, refused: Cause) -> Cause {
    match e.kind() {
        io::ErrorKind::TimedOut => Cause::TimedOut,
        _ if e.get_ref().is_some_and(|inner| inner.is::<Exited>()) => refused,
        _ => Cause::BuildFailed,
    }
}

/// Runs the command that `build` makes from the host's command for `program`, and returns its stdout (see `run`).
/// The deadline is the host's.
pub fn exec(host: &dyn Host, program: &str, build: impl FnOnce(&mut Command) -> &mut Command) -> io::Result<Vec<u8>> {
    let mut cmd = host.command(program).map_err(|e| io::Error::new(e.kind(), format!("cannot run {program}: {e}")))?;
    build(&mut cmd);
    run(&mut cmd, Some(host.deadline()))
}

/// Time the output pipes get after their command ended. A pipe that is still open then belongs to a process
/// outside the command's group, so the command fails instead of waiting for it.
const PIPE_GRACE: Duration = Duration::from_secs(5);

/// Reads `pipe` to its end on a thread. The bytes arrive on the returned channel.
pub fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// The bytes of a pipe that `drain` reads, after its command ended.
pub fn pipe_end(rx: &mpsc::Receiver<Vec<u8>>, program: &str) -> io::Result<Vec<u8>> {
    rx.recv_timeout(PIPE_GRACE).map_err(|_| io::Error::other(format!("{program}: a pipe stayed open after the command ended")))
}

/// Waits for `child`. At `until` its process group is killed. Returns the status and whether the limit passed.
/// Without a limit it waits for the child.
pub fn wait_child(child: &mut Child, until: Option<Instant>) -> io::Result<(ExitStatus, bool)> {
    let Some(until) = until else { return Ok((child.wait()?, false)) };
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false));
        }
        if Instant::now() >= until {
            // The child may share the worker's group (WorkerHost): its own processes (rustc under cargo) are found
            // first and killed with it, so none keeps writing after the limit.
            let tree = descendants(child.id());
            kill_group(child.id());
            for pid in tree {
                let _ = local_command("kill").args(["-KILL", &pid.to_string()]).stderr(Stdio::null()).status();
            }
            return Ok((child.wait()?, true));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The stdout of a command that stops at `until`: its process group is killed then, and the run is an error of kind
/// `TimedOut`. A command that exited with a failure status is an error with its stderr (`cause_of`: refused). The
/// command reads no input. The run does not wait for a pipe that a process outside the group keeps open: after the
/// command ended, the pipes get `PIPE_GRACE`.
pub fn run(cmd: &mut Command, until: Option<Instant>) -> io::Result<Vec<u8>> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("cannot start {program}: {e}")))?;
    let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let (status, late) =
        wait_child(&mut child, until).map_err(|e| io::Error::new(e.kind(), format!("cannot wait for {program}: {e}")))?;
    if late {
        return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{program} reached its time limit")));
    }
    let stdout = pipe_end(&out, &program)?;
    let stderr = pipe_end(&err, &program)?;
    // A command that the runner could not run, collect or that a signal stopped is an I/O error; only a command that
    // exited with a status is a failure of the command itself.
    if status.code().is_none() {
        return Err(io::Error::other(format!("{program} was stopped: {status}")));
    }
    if !status.success() {
        return Err(io::Error::other(Exited(format!("{program} failed: {}", String::from_utf8_lossy(&stderr).trim()))));
    }
    Ok(stdout)
}

/// The processes below `pid` (children, their children, ...), found with `pgrep -P`.
fn descendants(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        let Ok(o) = local_command("pgrep").args(["-P", &p.to_string()]).stderr(Stdio::null()).output() else { continue };
        for child in String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
            if !out.contains(&child) {
                out.push(child);
                todo.push(child);
            }
        }
    }
    out
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    /// A command that is not a group leader (the worker's children) and runs a child of its own: at the limit both go.
    #[test]
    fn the_limit_stops_the_processes_below_the_command_too() {
        let marker = format!("{}.{}", 61, std::process::id());
        let mut cmd = local_command("sh");
        cmd.args(["-c", &format!("sleep {marker} & wait")]);
        let err = run(&mut cmd, Some(Instant::now() + Duration::from_millis(500))).err();
        assert_eq!(err.map(|err| cause_of(&err, Cause::BuildFailed)), Some(Cause::TimedOut));
        std::thread::sleep(Duration::from_millis(200));
        let left = local_command("pgrep").args(["-f", &format!("sleep {marker}")]).output();
        assert!(left.is_ok_and(|left| left.stdout.trim_ascii().is_empty()), "a process below the command still runs");
    }

    #[test]
    fn an_exit_failure_is_refused_and_a_missing_program_is_a_failed_run() {
        let failed = run(local_command("sh").args(["-c", "echo no >&2; exit 3"]), None).err();
        assert_eq!(failed.as_ref().map(|e| cause_of(e, Cause::NpmCheckRefused)), Some(Cause::NpmCheckRefused));
        assert!(failed.is_some_and(|e| e.to_string().contains("no")));
        let missing = run(&mut local_command("/nonexistent/layr-no-program"), None).err();
        assert_eq!(missing.map(|e| cause_of(&e, Cause::NpmCheckRefused)), Some(Cause::BuildFailed));
    }
}
