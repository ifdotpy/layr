//! The local retest host, and the error causes of commands that adapters run (`layr_adapter::process`).

use anyhow::Result;
use layr_adapter::{process, Cause, Host};
use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

#[allow(clippy::disallowed_methods)]
fn local_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}

/// A host for runs in this process: the caller's own user, and a deadline that the caller sets. The
/// `layr retest prune` command uses it.
pub struct LocalHost {
    until: Instant,
}

impl LocalHost {
    /// Create a local command for retest and for test fixtures that own their process setup.
    pub(crate) fn prepare(program: impl AsRef<std::ffi::OsStr>) -> Command {
        local_command(program)
    }

    /// A host whose processes stop `limit` from now.
    pub fn new(limit: Duration) -> Self {
        LocalHost { until: Instant::now() + limit }
    }
}

impl Host for LocalHost {
    fn command(&self, program: &str) -> io::Result<Command> {
        use std::os::unix::process::CommandExt;
        let mut cmd = local_command(program);
        cmd.process_group(0);
        Ok(cmd)
    }

    fn deadline(&self) -> Instant {
        self.until
    }

    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn env_names(&self) -> Vec<String> {
        std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()).collect()
    }
}

/// The cause of a command's error (`layr_adapter::process::cause_of`); an error that is no I/O error is `refused`.
pub(crate) fn cause_of(e: &anyhow::Error, refused: Cause) -> Cause {
    e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).map_or(refused, |io| process::cause_of(io, refused))
}

/// The stdout of a command, with no time limit. A command that fails is an error with its stderr.
pub fn output(cmd: &mut Command) -> Result<Vec<u8>> {
    Ok(process::run(cmd, None)?)
}
