//! The interface between layr core and the cache adapters (issue #167). Core depends on this crate
//! only. An adapter crate implements `CacheAdapter`, and the binary registers the adapters at startup.
//! Core never names an adapter.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

mod outcome;
pub mod process;
mod spec;
pub mod transaction;

pub use layr_types::{ToolVersion, Tools};
pub use outcome::{Cause, Outcome, Pair, Problem, Restore};
pub use spec::{gate, Argv, Gate, Import, Op, Permit, Probe, Recipe, Spec};

/// What `CacheAdapter::relocate` changed: outputs rewritten for the new place, and outputs made stale; and what a
/// user should know that it cannot change, such as outputs that name a tool folder this machine does not have and so
/// build again.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Relocated {
    pub rewritten: usize,
    pub stale: usize,
    pub note: Option<String>,
}

/// What core gives an adapter: the processes to run, and the time limit.
pub trait Host {
    /// A command for `program` that runs as the line owner, with a clean environment and its own process
    /// group. An error when core cannot run commands for the owner.
    fn command(&self, program: &str) -> std::io::Result<Command>;
    /// The moment at which the adapter stops its processes and skips the folder.
    fn deadline(&self) -> Instant;
    /// Caller environment used by read-only diagnostics.
    fn env(&self, _name: &str) -> Option<String> {
        None
    }
    fn env_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// Run a read-only filesystem check with the caller's filesystem credentials.
    /// Commands must be created and spawned outside this scope.
    fn read_filesystem(&self, read: &mut dyn FnMut()) -> std::io::Result<()> {
        read();
        Ok(())
    }
    /// Clones the folder `src` to `dst` (which does not exist) in one step, where the file system can (APFS:
    /// one clonefile of the whole tree). Ok(false): not possible here, and nothing was made; the adapter copies.
    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<bool> {
        let _ = (src, dst);
        Ok(false)
    }
    /// A folder of core on the store's volume for an adapter's temporary copies, outside the line's work tree.
    /// None: the adapter keeps them next to the folder.
    fn scratch(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// A read-only cache diagnostic. A fix names a file and the lines to add or change.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub id: &'static str,
    pub warn: bool,
    pub text: String,
    pub fix: Option<(String, String)>,
}

impl Finding {
    pub fn new(id: &'static str, warn: bool, text: impl Into<String>) -> Self {
        Self { id, warn, text: text.into(), fix: None }
    }

    pub fn with_fix(mut self, file: impl Into<String>, lines: impl Into<String>) -> Self {
        self.fix = Some((file.into(), lines.into()));
        self
    }
}

/// An external store managed by a tool, for core's comparison with the line volume.
pub struct ToolStore {
    pub path: PathBuf,
    pub setting: &'static str,
}

/// What `CacheAdapter::inspect` found: findings, and the tool's store if it has one.
#[derive(Default)]
pub struct Inspection {
    pub findings: Vec<Finding>,
    pub store: Option<ToolStore>,
}

/// The same resolution is used by the CLI, the worker and manual retest pruning.
pub fn resolve<'a>(
    adapters: &'a [Box<dyn CacheAdapter>],
    setting: Option<&str>,
    folder: &Path,
) -> Result<&'a dyn CacheAdapter, String> {
    let mut all = adapters.iter().map(Box::as_ref);
    match setting {
        Some("none") => Err("pruning is off (prune=none)".into()),
        Some(name) => all.find(|adapter| adapter.spec().name == name).ok_or_else(|| format!("unknown prune adapter '{name}'")),
        None => all.find(|adapter| adapter.spec().detects(folder)).ok_or_else(|| "no adapter matches the folder".into()),
    }
}

/// The tools that `adapter`'s probes name for `folder`, for the check of its recipe: run through `host` in the folder's
/// project folder with the adapter's pins for their selector variables, in parallel. A probe that fails or prints no
/// version names nothing.
pub fn observe(host: &dyn Host, adapter: &dyn CacheAdapter, folder: &Path) -> Tools {
    // Only a recipe's check is gated in the folder's own process (`Op::Check`): no probe runs for anything else.
    if adapter.spec().recipe.is_none_or(|recipe| recipe.check.is_none()) {
        return Tools::new();
    }
    let (dir, pins, until) = (folder.parent().unwrap_or(folder), adapter.pins(folder), host.deadline());
    // The commands are made here (a host is not shared between threads), and run each on its own thread.
    let commands = adapter.spec().probes.iter().filter_map(|probe| {
        let mut command = host.command(probe.program).ok()?;
        let env = probe.env.iter().filter_map(|name| Some((*name, &pins.iter().rfind(|(key, _)| key == name)?.1)));
        command.args(probe.args).current_dir(dir).envs(env);
        Some((probe.program, command))
    });
    std::thread::scope(|s| {
        let runs: Vec<_> =
            commands.map(|(program, mut c)| s.spawn(move || (program, process::run(&mut c, Some(until))))).collect();
        let outputs = runs.into_iter().filter_map(|run| run.join().ok());
        outputs
            .filter_map(|(program, out)| {
                Some((program.to_owned(), ToolVersion::of(program, &String::from_utf8_lossy(&out.ok()?))?))
            })
            .collect()
    })
}

/// A cache adapter: data (`Spec`) and the hooks that a tool's private formats need. It builds a cache folder of a
/// line and prunes it to the live set of that build.
pub trait CacheAdapter: Send + Sync {
    fn spec(&self) -> &'static Spec;
    /// Values of key variables that the project pins (in order: the last one wins; an empty value is a pin too).
    /// Collecting them runs no process.
    fn pins(&self, _folder: &Path) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Builds the project's standard commands into `folder`, at its final path, so that the folder matches the line's
    /// files, and removes what they no longer need. A follow pass runs it before the save, and `layr retest prune` by
    /// hand. A failed build removes nothing, and says whether the folder is as it was (`Restore`). `tools`: what the
    /// line's probes name (`observe`). The default runs the spec's recipe in core's transaction.
    fn warm(&self, host: &dyn Host, folder: &Path, tools: &Tools) -> Outcome {
        transaction::run(host, self.spec(), folder, transaction::Step::Warm, tools)
    }
    /// Rewrites output built at another place, filesystem only, on core's private copy: `folder` is used at `at` from
    /// now on. Outputs that can name the new place are rewritten, the others that name the old one made stale. An
    /// error rejects the whole cache.
    fn relocate(&self, _permit: &Permit, _folder: &Path, _at: &Path) -> Result<Relocated, Problem> {
        Err(Problem::new(Cause::RelocationFailed, "the adapter has no relocation"))
    }
    /// The source files whose modification time the tool of `folder` compares with its output (absolute paths), so
    /// that an older time can make output of other bytes look current. An error: any file can be one, and why.
    fn timed(&self, _permit: &Permit, _folder: &Path) -> Result<Vec<PathBuf>, Problem> {
        Err(Problem::new(Cause::OlderTimesVetoed, "the adapter names no list"))
    }
    /// Read-only checks of the workspace and the matching cache folders, and the tool's store. Probes are offline.
    fn inspect(&self, _host: &dyn Host, _project: &Path, _folders: &[&Path]) -> Inspection {
        Inspection::default()
    }
}
