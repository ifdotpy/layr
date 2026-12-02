//! What a cache operation did, in types: the outcome of a build, why it fell short (a reason code that the decision
//! journal of core keeps and `layr doctor` shows), and whether a folder that a failed step changed was put back.

use serde::{Deserialize, Serialize};

macro_rules! causes {
    ($($(#[$doc:meta])* $name:ident = $code:literal,)*) => {
        /// Why a cache operation did not do all it was asked to, or why core decided against warm output. The code is
        /// stable (`<scope>.<reason>`): the journal stores it, and doctor's JSON names a finding by it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum Cause {
            $($(#[$doc])* #[serde(rename = $code)] $name,)*
        }

        impl Cause {
            pub fn code(self) -> &'static str {
                match self { $(Cause::$name => $code,)* }
            }
        }
    };
}

causes! {
    /// The project names no standard build for this folder.
    NotConfigured = "build.not-configured",
    /// A standard build command failed.
    BuildFailed = "build.failed",
    /// The step stopped at its time limit.
    TimedOut = "build.timed-out",
    /// The cache worker ended without a report.
    HookFailed = "build.hook-failed",
    /// Another process runs a step on the project folder.
    StepBusy = "build.busy",
    /// No live set: a sweep command wrote no build messages or unknown ones, or its plan failed (a folder could not be
    /// read); nothing was removed.
    NoBuildMessages = "cargo.sweep-no-messages",
    /// The lock of a profile folder could not be taken (busy, or no lock file); it was not swept.
    LockUnavailable = "cargo.lock-unavailable",
    /// Entries could not be removed.
    RemoveFailed = "sweep.remove-failed",
    /// `npm ci --dry-run` refused (a lockfile that does not fit package.json, or another refusal: the detail says);
    /// nothing was installed.
    NpmCheckRefused = "npm.check-refused",
    /// Package.json or the lockfile changed during the step.
    InputsChanged = "node.inputs-changed",
    /// Package.json or the lockfile could not be read.
    InputsUnreadable = "node.inputs-unreadable",
    /// The repair did not make the folder whole.
    RepairFailed = "repair.failed",
    /// No adapter can repair the folder.
    NoRepairAdapter = "repair.no-adapter",
    /// No saved cache fits.
    NoDonor = "take.no-donor",
    /// The cache key of the nearest cache differs.
    KeyMismatch = "take.key-mismatch",
    /// Gc removed the chosen cache meanwhile.
    Evicted = "take.evicted",
    /// The overlay is not on this machine.
    OverlayMissing = "take.overlay-missing",
    /// The source times of the cache could not be checked.
    ReceiptRefused = "take.receipt-refused",
    /// A link that the cache saw leads out of the line now, or to an ignored file.
    LinkOutside = "take.link-outside",
    /// The relocation of the cache failed.
    RelocationFailed = "relocate.failed",
    /// A cargo unit names generated output of a build script run that the copy does not hold.
    CargoForeignGeneratedOutput = "cargo.foreign-generated-output",
    /// The folder was built at another place.
    LocationMismatch = "relocate.location",
    /// Output was written after the source times were recorded; not saved.
    LateOutput = "save.late-output",
    /// Tracked files keep newer times.
    OlderTimesVetoed = "times.vetoed",
    /// The overlay's `timed-files` is no list of paths in the line: its cache is timed in full.
    TimedInvalid = "times.declaration-invalid",
    /// The source times of the caches could not be set.
    TimesNotSet = "times.not-set",
    /// The version of the tool that wrote the output is not known: a private operation (relocation, a narrowed time
    /// list, a sweep) was not run; the folder started cold, kept newer times, or was not swept.
    GateWriterUnknown = "gate.writer-unknown",
    /// The version of the tool that reads the output now is not known.
    GateReaderUnknown = "gate.reader-unknown",
    /// A version is out of the tested range of the operation (below its floor, a release found to differ, a
    /// pre-release), or the writer and the reader are in two ranges.
    GateUnqualified = "gate.unqualified-pair",
    /// The folder holds no state file of the package manager: any file can be compared by time.
    StateAbsent = "node.state-absent",
    /// The package manager's state file cannot be read as the tested format.
    StateMalformed = "node.state-malformed",
    /// The project uses a feature (patches, hooks, settings from other files) that can name any file.
    TimedBroad = "node.timed-broad",
    /// A merge kept a folder's install while a file that the install reads changed: run the install.
    InstallRequired = "recipe.install-required",
    /// The file system cannot clone: new blobs of the cache are byte copies.
    CloneUnsupported = "storage.clone-unsupported",
    /// The cache is on another file system than the object store: new blobs are byte copies.
    CloneCrossDevice = "storage.cross-device",
    /// The cache's reader gave no file to clone: new blobs were streamed (a copy).
    Streamed = "storage.streamed",
    /// Only an upper estimate of the cache storage is over the limit: no cache went.
    LimitUncertain = "limit.upper-estimate",
    /// The cache storage could not be measured (a folder that cannot be read): no cache went.
    LimitUnreadable = "limit.unreadable",
    /// The file system cannot share ranges: `gc --dedup` remapped nothing.
    DedupUnsupported = "dedup.unsupported",
    /// `gc --dedup` could not remap some files.
    DedupFailed = "dedup.failed",
}

/// Whether a folder that a failed step may have changed is as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Restore {
    /// The step changed the folder, and its copy is back.
    Confirmed,
    /// The step failed before it changed anything, or its tool writes each output whole.
    NotNeeded,
    /// The folder may be changed and is not put back: it is marked damaged and is not saved until a repair succeeds.
    Uncertain,
}

/// Why a step fell short: the code, the text for the terminal (never stored: it can hold tool output), and for a gate
/// that refused, the pair it saw (stored).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub cause: Cause,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<Pair>,
}

impl Problem {
    pub fn new(cause: Cause, detail: impl Into<String>) -> Problem {
        Problem { cause, detail: detail.into(), pair: None }
    }
}

/// A refusal raised as an error keeps its cause: the caller that reports it finds it again (`downcast`).
impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for Problem {}

/// What a gate saw: the operation, the program of its rows, and the versions that wrote and read the output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    pub op: crate::Op,
    pub program: String,
    pub writer: Option<layr_types::ToolVersion>,
    pub reader: Option<layr_types::ToolVersion>,
}

impl Pair {
    pub fn text(&self) -> String {
        let shown = |v: Option<&layr_types::ToolVersion>| v.map_or("unknown", layr_types::ToolVersion::as_str).to_owned();
        format!("{:?} {} {} -> {}", self.op, self.program, shown(self.writer.as_ref()), shown(self.reader.as_ref()))
    }
}

/// What a build of a cache folder (`CacheAdapter::warm`) did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Nothing ran (an automatic no-op: the hook is off, or no adapter detects the folder), and why.
    Disabled(String),
    /// The build ran, and the sweep removed what it no longer needs (`freed` bytes; zero is a sweep too).
    Done { freed: u64 },
    /// The build ran; the sweep did not, and nothing was removed.
    Skipped { problem: Problem },
    /// The build ran; the sweep left some entries.
    Partial { freed: u64, problem: Problem },
    /// The build failed or did not run.
    Failed { problem: Problem, restore: Restore },
}

impl Outcome {
    pub fn failed(cause: Cause, detail: impl Into<String>, restore: Restore) -> Outcome {
        Outcome::Failed { problem: Problem::new(cause, detail), restore }
    }

    /// Nothing is left to build: the build ran to its end (the folder holds a consistent build), or none was to run.
    pub fn built(&self) -> bool {
        !matches!(self, Outcome::Failed { .. })
    }

    /// The folder may be changed and is not put back.
    pub fn uncertain(&self) -> bool {
        self.restore() == Some(Restore::Uncertain)
    }

    /// Whether a failed step's folder is as it was, if the step failed.
    pub fn restore(&self) -> Option<Restore> {
        match self {
            Outcome::Failed { restore, .. } => Some(*restore),
            _ => None,
        }
    }

    /// The problem of the outcome, if it fell short.
    pub fn problem(&self) -> Option<&Problem> {
        match self {
            Outcome::Skipped { problem } | Outcome::Partial { problem, .. } | Outcome::Failed { problem, .. } => Some(problem),
            Outcome::Disabled(_) | Outcome::Done { .. } => None,
        }
    }

    /// One line for the terminal: what was done (`with` the adapter that did it), and why not more.
    pub fn text(&self, with: Option<&str>) -> String {
        let by = with.map(|name| format!(" with {name}")).unwrap_or_default();
        let mb = |bytes: &u64| *bytes as f64 / 1e6;
        match self {
            Outcome::Disabled(why) => format!("skipped: {why}"),
            Outcome::Done { freed } => format!("pruned{by}, freed {:.1} MB", mb(freed)),
            Outcome::Skipped { problem } => format!("built{by}; sweep skipped, nothing removed: {}", problem.detail),
            Outcome::Partial { freed, problem } => {
                format!("built{by}; swept in part, freed {:.1} MB: {}", mb(freed), problem.detail)
            }
            Outcome::Failed { problem, restore } => {
                // In the order of `Restore`'s variants.
                let state = ["the folder is put back", "nothing to put back", "the folder may be changed and is not put back"];
                format!("not built{by}: {}; {}", problem.detail, state[*restore as usize])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_the_serialized_names() -> serde_json::Result<()> {
        for cause in [Cause::NpmCheckRefused, Cause::NoBuildMessages, Cause::TimesNotSet] {
            let text = serde_json::to_string(&cause)?;
            assert_eq!(text, format!("\"{}\"", cause.code()));
            assert_eq!(serde_json::from_str::<Cause>(&text)?, cause);
        }
        Ok(())
    }

    #[test]
    fn an_outcome_round_trips_and_names_its_state() -> serde_json::Result<()> {
        let failed = Outcome::failed(Cause::BuildFailed, "cargo build: exit 101", Restore::Uncertain);
        assert_eq!(serde_json::from_str::<Outcome>(&serde_json::to_string(&failed)?)?, failed);
        assert!(failed.uncertain() && !failed.built());
        let skipped = Outcome::Skipped { problem: Problem::new(Cause::NoBuildMessages, "cargo metadata wrote none") };
        assert!(skipped.built() && skipped.text(None).contains("sweep skipped"));
        assert!(!skipped.text(None).contains("pruned"));
        Ok(())
    }
}
