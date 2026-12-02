//! What an adapter declares as data (`Spec`): how core finds its folders and keys them, the commands that make a
//! folder match the line (`Recipe`), and the tested range of tool releases per private operation (`Gate`).
//! Only `gate` makes a `Permit`, the proof that a private hook may run.

use crate::{Cause, Pair, Problem};
use layr_types::{Release, ToolVersion, Tools};
use std::path::Path;

pub type Argv = &'static [&'static str];

/// An adapter's data. Core reads it; the adapter's code is only what a tool's private format needs.
#[derive(Clone, Copy)]
pub struct Spec {
    /// The adapter name: the value of the overlay property `prune`.
    pub name: &'static str,
    /// The cache folder's name (`target`), detected when `beside` is next to it and none of `unless_beside` is.
    pub folder: &'static str,
    pub beside: &'static str,
    pub unless_beside: Argv,
    /// Git import treats a folder of this name as a cache when this file is next to it, else ignores it.
    pub import_beside: &'static str,
    /// Additional search directories for commands running as a line owner (relative: below the owner's home).
    pub bin_dirs: Argv,
    /// Lock files that a build of the tool holds, in the folder and two levels below it.
    pub locks: Argv,
    /// Output relocates to another place by default (`Relocate` rows); else only after an explicit opt-in, unchanged.
    pub portable: bool,
    /// Variables that change the output, and a rule for more of them (a tool-specific prefix or suffix).
    pub key_env: Argv,
    pub key_env_like: fn(&str) -> bool,
    /// The commands that name the tools: the first key probe is the key part `toolchain`, each other key probe
    /// `toolchain:<program>`. Every probe that prints a version names its program for the gates.
    pub probes: &'static [Probe],
    pub gates: &'static [Gate],
    pub recipe: Option<Recipe>,
}

/// A command that names a tool, run as the line owner in the project folder.
pub struct Probe {
    pub program: &'static str,
    pub args: Argv,
    /// Caller variables that select the tool, passed only when the caller owns the line.
    pub env: Argv,
    /// Its output is part of the cache key.
    pub key: bool,
}

/// The documented commands that make a folder match the line, run at its final path inside core's transaction
/// (`transaction::run`): `check` first (it changes nothing), then `warm`; `repair` makes a damaged folder whole.
#[derive(Clone, Copy)]
pub struct Recipe {
    pub program: &'static str,
    pub check: Option<Argv>,
    /// The cause of a refusal by `check`.
    pub check_refused: Cause,
    pub warm: &'static [Argv],
    pub repair: Argv,
    /// Project files next to the folder that a step must leave as they were (their bytes; for the `beside` lockfile,
    /// which npm writes in its own format, the same JSON value); their bytes, times and modes are put back after every
    /// step.
    pub protect: Argv,
    pub env: &'static [(&'static str, &'static str)],
    /// The recipe refuses a folder with one of these next to it.
    pub refuse_beside: Argv,
    /// Other project files that the install reads: a merge that changes one of these or of `protect` while the folder
    /// keeps its output leaves an install that may not fit (core says `recipe.install-required`).
    pub inputs: Argv,
}

/// Whether Git import should keep scanning a directory or treat it as a cache boundary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Import {
    Other,
    Ignore,
    Cache,
}

impl Spec {
    /// The folder's project folder, when the folder has the adapter's name and its file next to it (an adapter that a
    /// setting names explicitly runs on it).
    pub fn root<'a>(&self, folder: &'a Path) -> Option<&'a Path> {
        folder
            .parent()
            .filter(|root| folder.file_name().is_some_and(|name| name == self.folder) && root.join(self.beside).is_file())
    }

    /// Whether the adapter applies to `folder` when no setting names one.
    pub fn detects(&self, folder: &Path) -> bool {
        self.root(folder).is_some_and(|root| !self.unless_beside.iter().any(|name| root.join(name).is_file()))
    }

    pub fn import(&self, folder: &Path) -> Import {
        match folder.parent() {
            _ if folder.file_name().is_none_or(|name| name != self.folder) => Import::Other,
            Some(root) if root.join(self.import_beside).is_file() => Import::Cache,
            _ => Import::Ignore,
        }
    }
}

/// A private operation that a gate admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Op {
    /// Rewrite a cache built at another place.
    Relocate,
    /// Narrow the source files whose times the tool compares.
    Timed,
    /// Remove what a build no longer needs.
    Sweep,
    /// Run the recipe's documented check, which must change nothing (npm 9.9.4's `ci --dry-run` empties the folder).
    Check,
}

/// The releases of `program` that `op` admits: from `from` (the oldest that the canary tests), before `until` (the first
/// release found to differ), without `except` (single releases found to differ). A pre-release is in no range. The
/// bytes still decide: the hook checks them and refuses what it does not know; a version only denies.
pub struct Gate {
    pub op: Op,
    pub program: &'static str,
    pub from: Release,
    pub until: Option<Release>,
    pub except: &'static [Release],
}

impl Gate {
    /// Why this row does not admit `version`.
    fn refuses(&self, version: &ToolVersion) -> Option<&'static str> {
        let Some(r) = version.release() else { return Some("a pre-release") };
        let differs = self.until.is_some_and(|until| r >= until) || self.except.contains(&r);
        (r < self.from).then_some("below the tested floor").or(differs.then_some("a release found to differ"))
    }
}

/// The proof that `gate` admitted an operation; only `gate` makes one.
pub struct Permit {
    row: &'static Gate,
}

impl Permit {
    /// Whether a row of `spec` admitted `op`; a permit of another operation or adapter admits nothing.
    pub fn check(&self, spec: &Spec, op: Op) -> Result<(), Problem> {
        match spec.gates.iter().any(|row| std::ptr::eq(row, self.row)) && self.row.op == op {
            true => Ok(()),
            false => Err(Problem::new(Cause::GateUnqualified, format!("{op:?}: a permit of another operation"))),
        }
    }
}

/// Admits `op` when one of `spec`'s rows for it admits both the writer's and the reader's version of its program (two
/// rows: the hook logic differs, and a pair across them is refused). Otherwise the problem says which side is unknown,
/// or why a version is not admitted.
pub fn gate(spec: &'static Spec, op: Op, writer: &Tools, reader: &Tools) -> Result<Permit, Problem> {
    let rows = || spec.gates.iter().filter(|row| row.op == op);
    let admits = |tools: &Tools, row: &Gate| tools.get(row.program).is_some_and(|v| row.refuses(v).is_none());
    if let Some(row) = rows().find(|row| admits(writer, row) && admits(reader, row)) {
        return Ok(Permit { row });
    }
    let program = rows().next().map_or(spec.name, |row| row.program);
    let pair =
        Pair { op, program: program.to_owned(), writer: writer.get(program).cloned(), reader: reader.get(program).cloned() };
    // The first side that no row admits, with the first row's reason.
    let why =
        |v: &ToolVersion| rows().all(|row| row.refuses(v).is_some()).then(|| rows().find_map(|row| row.refuses(v))).flatten();
    let (cause, why) = match (&pair.writer, &pair.reader) {
        (None, _) => (Cause::GateWriterUnknown, "not known"),
        (_, None) => (Cause::GateReaderUnknown, "not known"),
        (Some(w), Some(r)) => (Cause::GateUnqualified, why(w).or_else(|| why(r)).unwrap_or("not in one tested range")),
    };
    Err(Problem { cause, detail: format!("{}: {why}", pair.text()), pair: Some(pair) })
}

#[cfg(test)]
mod tests {
    use super::*;

    static SPEC: Spec = Spec {
        name: "t",
        folder: "out",
        beside: "t.toml",
        unless_beside: &[],
        import_beside: "t.toml",
        bin_dirs: &[],
        locks: &[],
        portable: true,
        key_env: &[],
        key_env_like: |_| false,
        probes: &[],
        gates: &[
            // Two rows: the hook logic differs from 3.0.0 on.
            Gate { op: Op::Relocate, program: "t", from: [1, 0, 0], until: Some([3, 0, 0]), except: &[[2, 1, 0]] },
            Gate { op: Op::Relocate, program: "t", from: [3, 0, 0], until: None, except: &[] },
            Gate { op: Op::Sweep, program: "t", from: [2, 0, 0], until: None, except: &[] },
        ],
        recipe: None,
    };

    fn tools(version: &str) -> Tools {
        Tools::from_iter(layr_types::ToolVersion::try_from(version.to_owned()).map(|v| ("t".to_owned(), v)))
    }

    #[test]
    fn a_gate_admits_a_pair_in_one_range_and_says_why_it_refuses() {
        let [one, two, newer, beta, excepted, three] = ["1.0.0", "2.0.0", "2.9.9", "2.0.0-beta.1", "2.1.0", "3.0.0"].map(tools);
        let from = |permit: Result<Permit, Problem>| permit.ok().map(|p| p.row.from);
        assert_eq!(from(gate(&SPEC, Op::Relocate, &one, &newer)), Some([1, 0, 0]));
        assert_eq!(from(gate(&SPEC, Op::Relocate, &three, &tools("17.0.0"))), Some([3, 0, 0]));
        // A permit admits its own operation only.
        assert!(gate(&SPEC, Op::Sweep, &two, &two).is_ok_and(|p| p.check(&SPEC, Op::Relocate).is_err()));
        let why = |op, w: &Tools, r: &Tools| gate(&SPEC, op, w, r).err().map(|p| (p.cause, p.detail));
        let unqualified = |detail: &str| Some((Cause::GateUnqualified, detail.to_owned()));
        assert_eq!(why(Op::Sweep, &one, &two), unqualified("Sweep t 1.0.0 -> 2.0.0: below the tested floor"));
        assert_eq!(why(Op::Relocate, &one, &beta), unqualified("Relocate t 1.0.0 -> 2.0.0-beta.1: a pre-release"));
        assert_eq!(why(Op::Relocate, &excepted, &one), unqualified("Relocate t 2.1.0 -> 1.0.0: a release found to differ"));
        assert_eq!(why(Op::Relocate, &two, &three), unqualified("Relocate t 2.0.0 -> 3.0.0: not in one tested range"));
        assert_eq!(why(Op::Timed, &one, &one), unqualified("Timed t 1.0.0 -> 1.0.0: not in one tested range"));
        let unknown = (Cause::GateWriterUnknown, "Relocate t unknown -> 2.0.0: not known".to_owned());
        assert_eq!(why(Op::Relocate, &Tools::new(), &two), Some(unknown));
        assert_eq!(why(Op::Relocate, &one, &Tools::new()).map(|w| w.0), Some(Cause::GateReaderUnknown));
    }

    #[test]
    fn detection_and_import_follow_the_markers() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("layr-spec-{}", std::process::id()));
        std::fs::create_dir_all(root.join("out"))?;
        assert!(!SPEC.detects(&root.join("out")) && SPEC.import(&root.join("out")) == Import::Ignore);
        std::fs::write(root.join("t.toml"), "")?;
        assert!(SPEC.detects(&root.join("out")) && SPEC.import(&root.join("out")) == Import::Cache);
        assert!(SPEC.import(&root.join("other")) == Import::Other);
        std::fs::remove_dir_all(root)
    }
}
