//! Core's transaction around an adapter's documented commands (`Recipe`): the folder is copied first and put back on
//! any failure, the protected project files keep their bytes, times and modes, and after a stop at the hard limit
//! `recover` puts the copy back. Damage repair runs the recipe's repair in the same transaction. The commands run at
//! the folder's final path, as the line owner.

use crate::process::{cause_of, exec};
use crate::{gate, Cause, Host, Op, Outcome, Problem, Recipe, Restore, Spec, Tools};
use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

type Fallible<T> = Result<T, String>;

/// Which commands of the recipe run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `check`, then `warm`.
    Warm,
    /// `repair`.
    Repair,
}

/// Bytes of the files under `p`, each inode counted once. A hard link of a file counts its bytes once.
pub fn tree_bytes(p: &Path) -> u64 {
    let mut out = BTreeMap::new();
    visit_inodes(p, &mut out);
    out.values().map(|(_, _, len)| len).sum()
}

/// The inodes under `p` by (device, inode): (names seen, links, length).
pub fn visit_inodes(p: &Path, out: &mut BTreeMap<(u64, u64), (u64, u64, u64)>) {
    let Ok(m) = p.symlink_metadata() else { return };
    if m.is_dir() {
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            visit_inodes(&e.path(), out);
        }
    } else {
        let e = out.entry((m.dev(), m.ino())).or_insert((0, m.nlink(), m.len()));
        e.0 += 1;
    }
}

/// The bytes of the regular file at `path`, from one open that never waits (a FIFO).
pub fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("no regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A private copy, preserving metadata and links, by the host's whole-tree clone where it has one. The caller owns
/// cleanup on failure.
pub fn copy_tree(host: &dyn Host, src: &Path, dst: &Path) -> io::Result<()> {
    if host.clone_tree(src, dst)? {
        return Ok(());
    }
    let (program, args): (&str, &[&str]) =
        if cfg!(target_os = "macos") { ("/bin/cp", &["-cRp"]) } else { ("cp", &["-a", "--reflink=auto"]) };
    exec(host, program, |command| command.args(args).arg(src).arg(dst)).map(drop)
}

/// Where the copy and the moved-aside folder of `root/<folder>` live: in the host's scratch folder when it is on the
/// same volume as the folder (renames stay cheap, and nothing shows in the line's work tree), else next to it.
/// `legacy`: the scratch name of layr before 0.61, which named the project folder alone (only node_modules had a copy).
fn places(host: &dyn Host, spec: &Spec, root: &Path, legacy: bool) -> (PathBuf, PathBuf) {
    use std::hash::{Hash, Hasher};
    if let Some(dir) = host.scratch() {
        let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if std::fs::create_dir_all(&dir).is_ok() && device(&dir).is_some() && device(&dir) == device(root) {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            match legacy {
                true => root.hash(&mut h),
                false => (root, spec.folder).hash(&mut h),
            }
            let key = format!("{:016x}", h.finish());
            return (dir.join(format!("{key}.layr-prune")), dir.join(format!("{key}.layr-broken")));
        }
    }
    (root.join(format!("{}.layr-prune", spec.folder)), root.join(format!("{}.layr-broken", spec.folder)))
}

struct ProjectLock(std::fs::File);

impl Drop for ProjectLock {
    fn drop(&mut self) {
        // A child forked by another thread can keep this file description open until exec.
        let _ = self.0.unlock();
    }
}

/// Serializes the steps and recoveries on the project folder `root` across processes (a prune by hand runs beside a
/// follow pass): the lock is held until the guard is dropped.
fn lock(root: &Path) -> Fallible<ProjectLock> {
    let dir = std::fs::File::open(root).map_err(|e| format!("cannot open {}: {e}", root.display()))?;
    match dir.try_lock() {
        Ok(()) => Ok(ProjectLock(dir)),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!("another step runs on {}", root.display())),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("cannot lock {}: {e}", root.display())),
    }
}

/// Runs the recipe's `step` on `folder` so that the folder and the protected project files end either as the
/// commands left them, all verified, or as they were before. Before anything changes: the protected files are read
/// (`ProjectFiles`), an interrupted step is rolled back, and `check` refuses input that does not fit. The folder is
/// copied; after the commands the protected files are compared before anything is put back (a command that changed
/// one fails), put back while the copy can still go back, and only then is the copy retired. On a failure the folder
/// and the files are both put back; the folder counts as put back only when both were. Done: the bytes the step freed.
/// A recipe that protects no file runs its commands without a copy: its tool writes each output whole. `tools`: the
/// tools that the line's probes name; the check runs only on a version whose check was tested to change nothing.
pub fn run(host: &dyn Host, spec: &'static Spec, folder: &Path, step: Step, tools: &Tools) -> Outcome {
    let not_built = |cause, detail: String| Outcome::failed(cause, detail, Restore::NotNeeded);
    let Some(recipe) = &spec.recipe else { return not_built(Cause::NotConfigured, "the adapter has no build".into()) };
    let root = spec.root(folder).filter(|root| !recipe.refuse_beside.iter().any(|name| root.join(name).exists()));
    let Some(root) = root else {
        let refused = recipe.refuse_beside.iter().map(|name| format!(" (and no {name})")).collect::<String>();
        return not_built(Cause::NotConfigured, format!("{} needs {} next to {}{refused}", spec.name, spec.folder, spec.beside));
    };
    let (check, steps) = match step {
        Step::Warm => (recipe.check, recipe.warm),
        Step::Repair => (None, std::slice::from_ref(&recipe.repair)),
    };
    // Nothing ran: a check of a version that was not tested to change nothing never starts.
    if let (Some(_), Err(problem)) = (check, gate(spec, Op::Check, tools, tools)) {
        return Outcome::Failed { problem, restore: Restore::NotNeeded };
    }
    let run =
        |args: &[&str]| exec(host, recipe.program, |c| c.args(args).current_dir(root).envs(recipe.env.iter().copied())).map(drop);
    let failed = |args: &[&str], refused, e: io::Error| {
        Problem::new(cause_of(&e, refused), format!("{} {}: {e}", recipe.program, args.join(" ")))
    };
    // A recipe that protects no file keeps no copy: its commands run at the folder as it is.
    if recipe.protect.is_empty() {
        let commands = check
            .map(|args| (args, recipe.check_refused))
            .into_iter()
            .chain(steps.iter().map(|args| (*args, Cause::BuildFailed)));
        return match commands.into_iter().find_map(|(args, refused)| Some(failed(args, refused, run(args).err()?))) {
            Some(problem) => Outcome::Failed { problem, restore: Restore::NotNeeded },
            None => Outcome::Done { freed: 0 },
        };
    }
    let _lock = match lock(root) {
        Ok(lock) => lock,
        Err(e) => return not_built(Cause::StepBusy, e),
    };
    let inputs = match ProjectFiles::read(recipe, root) {
        Ok(inputs) => inputs,
        Err(e) => return not_built(Cause::InputsUnreadable, e),
    };
    let (copy_path, broken) = match roll_back(host, spec, folder) {
        Ok(rolled) => rolled,
        Err(e) => return Outcome::failed(Cause::RepairFailed, e, Restore::Uncertain),
    };
    // A retired copy that stays (it cannot be removed) would block this step's retirement: nothing starts.
    if broken.symlink_metadata().is_ok() {
        return not_built(Cause::RemoveFailed, format!("an old copy stays at {}", broken.display()));
    }
    // Before the folder is copied: the check changes nothing (`npm ci --dry-run`, as npm documents it), so a refusal
    // leaves the folder as it is (a copy put back would replace a managed folder with a plain one); the files go back.
    if let Some((args, Err(e))) = check.map(|args| (args, run(args))) {
        // A check that did not start or did not end compared nothing: only a refusal is the tool's.
        let problem = failed(args, recipe.check_refused, e);
        return match inputs.put_back() {
            Ok(()) => Outcome::Failed { problem, restore: Restore::NotNeeded },
            Err(e) => Outcome::failed(problem.cause, format!("{}; {e}", problem.detail), Restore::Uncertain),
        };
    }
    let existed = folder.exists();
    let before = tree_bytes(folder);
    if let Some(Err(e)) = existed.then(|| copy(host, folder, &copy_path)) {
        return match inputs.put_back() {
            Ok(()) => not_built(cause_of(&e, Cause::BuildFailed), format!("cannot copy {}: {e}", spec.folder)),
            Err(back) => Outcome::failed(
                cause_of(&e, Cause::BuildFailed),
                format!("cannot copy {}: {e}; {back}", spec.folder),
                Restore::Uncertain,
            ),
        };
    }
    let mut problem = steps.iter().find_map(|args| Some(failed(args, Cause::BuildFailed, run(args).err()?)));
    // Before anything is put back: a changed input fails the step, so its output never stays.
    let changed = inputs.changed(spec.beside);
    if problem.is_none() && !changed.is_empty() {
        problem = Some(Problem::new(Cause::InputsChanged, format!("{} changed during the step", changed.join(", "))));
    }
    let files_back = inputs.put_back();
    let Some(mut problem) = problem.or_else(|| files_back.as_ref().err().map(|e| Problem::new(Cause::InputsChanged, e.clone())))
    else {
        // Under the name of a removal: a stop during the slow delete leaves no partial copy to put back.
        if let Some(Err(e)) = existed.then(|| std::fs::rename(&copy_path, &broken)) {
            let detail = format!("cannot retire the copy of {}: {e}", spec.folder);
            return Outcome::failed(Cause::RemoveFailed, detail, Restore::Uncertain);
        }
        // The install is verified; an old copy that stays is a cleanup that failed, and its bytes are not freed.
        let removed = existed.then(|| std::fs::remove_dir_all(&broken));
        let freed = before.saturating_sub(tree_bytes(folder) + tree_bytes(&broken));
        return match removed {
            Some(Err(e)) => {
                Outcome::Partial { freed, problem: Problem::new(Cause::RemoveFailed, format!("old copy stays: {e}")) }
            }
            _ => Outcome::Done { freed },
        };
    };
    let folder_back = match existed {
        true => restore(folder, &copy_path, &broken).map_err(|e| format!("{e}; the copy is at {}", copy_path.display())),
        false => remove_tree(folder).map_err(|e| format!("cannot remove the new {}: {e}", spec.folder)),
    };
    let errors: Vec<String> = [folder_back, files_back].into_iter().filter_map(Result::err).collect();
    // Put back counts only when the files read as before in their final state (a link written through can name a file
    // that the folder's copy does not hold).
    let restore =
        if errors.is_empty() && inputs.changed(spec.beside).is_empty() { Restore::Confirmed } else { Restore::Uncertain };
    problem.detail = [vec![std::mem::take(&mut problem.detail)], errors].concat().join("; ");
    Outcome::Failed { problem, restore }
}

/// Puts `folder` back in the state before an interrupted step (its processes were stopped): the copy of the step goes
/// back. The folder stays uncertain: without a finished copy nothing tells whether the step changed it (a first
/// install, a stop before the copy was named), and with one the step may have written a protected file, which the
/// copy does not match. A repair installs again. Runs no process.
pub fn recover(host: &dyn Host, spec: &Spec, folder: &Path) -> Result<Restore, String> {
    match spec.recipe.as_ref().is_some_and(|recipe| !recipe.protect.is_empty()) {
        // A recipe without protected files keeps no copy: its tool writes each output whole.
        false => Ok(Restore::NotNeeded),
        true => {
            let _lock = folder.parent().map(lock).transpose()?;
            roll_back(host, spec, folder).map(|_| Restore::Uncertain)
        }
    }
}

/// Before a step on `folder` (the copies belong to its project folder, whatever folder an adapter setting names):
/// removes what an interrupted step left (`leftovers`) and puts back its finished copy. Returns where the copy and the
/// moved-aside folder live (`places`).
fn roll_back(host: &dyn Host, spec: &Spec, folder: &Path) -> Fallible<(PathBuf, PathBuf)> {
    let root = folder.parent().filter(|_| folder.file_name().is_some_and(|n| n == spec.folder));
    let root = root.ok_or_else(|| format!("the {} adapter needs a folder named {}", spec.name, spec.folder))?;
    let (copy_path, broken) = places(host, spec, root, false);
    // A finished copy of an older layr's step goes back too.
    let (legacy, legacy_broken) = places(host, spec, root, true);
    let _ = std::fs::remove_dir_all(legacy_broken);
    if legacy.exists() && !copy_path.exists() {
        std::fs::rename(&legacy, &copy_path).map_err(|e| format!("cannot take the copy at {}: {e}", legacy.display()))?;
    }
    leftovers(spec, root, &copy_path, &broken);
    if copy_path.exists() {
        restore(folder, &copy_path, &broken).map_err(|e| format!("cannot restore {} from its copy: {e}", spec.folder))?;
    }
    Ok((copy_path, broken))
}

/// The protected project files next to the folder that a tool may write (`npm install` writes `package-lock.json`
/// again, with its own format and a new time): whether each was there, with its bytes and time, before a step. A
/// cache step changes the folder only; the files of the line stay as the line saved them.
struct ProjectFiles(Vec<(PathBuf, Saved)>);

/// A project file before a step: its bytes, its metadata (time and mode: the executable bit is tracked), and the
/// target of its entry when it was a link. None: no entry.
type Saved = Option<(Vec<u8>, std::fs::Metadata, Option<PathBuf>)>;

/// Whether the file at `path` has the mode of `meta` and lost none of its hard links.
fn kept_meta(path: &Path, meta: &std::fs::Metadata) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.permissions() == meta.permissions() && m.nlink() >= meta.nlink())
}

impl ProjectFiles {
    /// An existing file that cannot be read is an error: the step could not tell its change, nor put it back.
    fn read(recipe: &Recipe, root: &Path) -> Fallible<ProjectFiles> {
        let mut files = Vec::new();
        for path in recipe.protect.iter().map(|name| root.join(name)) {
            let seen = match read_regular(&path) {
                Ok(bytes) => {
                    let meta = std::fs::metadata(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                    Some((bytes, meta, std::fs::read_link(&path).ok()))
                }
                // Absent: no entry at all (a link that names nothing is a file that cannot be read).
                Err(e) if e.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err() => None,
                Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
            };
            files.push((path, seen));
        }
        Ok(ProjectFiles(files))
    }

    /// The names of the files whose content differs from before: other bytes (for the lockfile `lock`, which npm
    /// writes in its own format, other bytes that are not the same JSON value), a file that came or went, or one that
    /// cannot be read now.
    fn changed(&self, lock: &str) -> Vec<String> {
        let same = |path: &Path, now: &[u8], was: &[u8]| {
            let value = |bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok();
            now == was || path.ends_with(lock) && value(now).is_some_and(|now| Some(now) == value(was))
        };
        self.0
            .iter()
            .filter(|(path, was)| match (read_regular(path), was) {
                (Ok(now), Some((was, meta, link))) => {
                    !same(path, &now, was)
                        || std::fs::read_link(path).ok() != *link
                        // A folder put back has its own copy of a name of a file in it: that file lost a link.
                        || !kept_meta(path, meta)
                }
                (Err(e), None) => e.kind() != io::ErrorKind::NotFound,
                _ => true,
            })
            .map(|(path, _)| path.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect()
    }

    /// Puts back each file's bytes and time, and removes one that was not there; every file is attempted.
    fn put_back(&self) -> Fallible<()> {
        // An entry that cannot go stops its put-back: nothing is written through a link that a step made.
        let unlink = |path: &Path| match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        let put = |path: &Path, was: &Saved| -> io::Result<()> {
            let Some((bytes, meta, link)) = was else { return unlink(path) };
            // The entry as it was first (a link to its target, or a regular file, the original inode), then its bytes:
            // never written through a link that a step made, nor into another file's inode (a hard link a step made).
            let (id, saved) = (|p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino())), Some((meta.dev(), meta.ino())));
            if std::fs::read_link(path).ok() != *link || link.is_none() && id(path).is_some_and(|now| Some(now) != saved) {
                unlink(path)?;
                if let Some(target) = link {
                    std::os::unix::fs::symlink(target, path)?;
                }
            }
            // Through a link only into the file it named: another file or none there (a step's link) is not written.
            if link.is_some() && id(path) != saved {
                return Err(io::Error::other("its link does not name its file now"));
            }
            if read_regular(path).ok().as_ref() != Some(bytes) {
                // Into the original inode (its other names too); a step may have taken its owner's read or write.
                if let Ok(now) = std::fs::metadata(path) {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(now.permissions().mode() | 0o600))?;
                }
                std::fs::write(path, bytes)?;
            }
            // The owner sets the time through any open file; the mode goes back last.
            if std::fs::metadata(path).and_then(|m| m.modified()).ok() != Some(meta.modified()?) {
                std::fs::File::open(path)?.set_modified(meta.modified()?)?;
            }
            if !kept_meta(path, meta) {
                std::fs::set_permissions(path, meta.permissions())?;
            }
            // A file with other hard-link names that is now another inode lost them: put back, but not as it was.
            if link.is_none() && meta.nlink() >= 2 && id(path) != saved {
                return Err(io::Error::other("its other hard-link names lost it"));
            }
            Ok(())
        };
        let errors: Vec<String> = (self.0.iter())
            .filter_map(|(path, was)| put(path, was).err().map(|e| format!("cannot put {} back: {e}", path.display())))
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// The name of a copy while it is made: only a finished copy gets its final name, so a stop in the middle of the
/// copy never leaves a partial copy that a recovery would put in place of the whole folder.
fn part_of(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dst.with_file_name(name)
}

/// Removes what an interrupted step left next to the folder and at `copy` and `broken` (`places`): a changed folder
/// that a restore moved aside (`.layr-broken`, deleted last and slowly) and a copy cut short (`.part`). Neither is ever
/// put back.
fn leftovers(spec: &Spec, root: &Path, copy: &Path, broken: &Path) {
    let next = (root.join(format!("{}.layr-broken", spec.folder)), part_of(&root.join(format!("{}.layr-prune", spec.folder))));
    for dir in [next.0, next.1, broken.to_path_buf(), part_of(copy)] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A copy-on-write copy of `src` at `dst`, with its times and modes. A failed copy leaves nothing behind.
fn copy(host: &dyn Host, src: &Path, dst: &Path) -> io::Result<()> {
    let part = part_of(dst);
    // `leftovers` removed an old part: one that stays (it cannot be removed) would take the copy inside itself.
    if part.symlink_metadata().is_ok() {
        return Err(io::Error::other(format!("an old copy cut short stays at {}", part.display())));
    }
    let made = copy_tree(host, src, &part).and_then(|()| std::fs::rename(&part, dst));
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&part);
    }
    made
}

/// Puts the copy of `folder` back in place of the changed `folder`. Two renames, then the slow delete: a stop at
/// any point leaves either the copy or the restored folder whole (the changed folder waits in `.layr-broken`).
fn restore(folder: &Path, copy_path: &Path, broken: &Path) -> Fallible<()> {
    let _ = std::fs::remove_dir_all(broken);
    if folder.exists() {
        std::fs::rename(folder, broken).map_err(|e| format!("cannot move the changed folder aside: {e}"))?;
    }
    std::fs::rename(copy_path, folder).map_err(|e| format!("cannot move the copy back: {e}"))?;
    // A folder moved aside that stays can hold a name that the files put back share (a hard link): not put back.
    remove_tree(broken).map_err(|e| format!("cannot remove the folder moved aside: {e}"))
}

/// Removes a tree; one that is not there counts as removed.
fn remove_tree(path: &Path) -> io::Result<()> {
    std::fs::remove_dir_all(path).or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
}
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn clone_copy_uses_the_system_cp_instead_of_path() {
        struct CheckProgram;
        impl Host for CheckProgram {
            fn command(&self, program: &str) -> std::io::Result<std::process::Command> {
                assert_eq!(program, "/bin/cp");
                Err(std::io::ErrorKind::NotFound.into())
            }

            fn deadline(&self) -> std::time::Instant {
                unreachable!("the test host never starts a process")
            }
        }

        // Stop at command selection; no filesystem copy or PATH lookup occurs.
        assert!(copy(&CheckProgram, Path::new(""), Path::new("")).is_err());
    }
}

#[cfg(test)]
mod rollback_tests {
    use super::*;
    use crate::{Recipe, Spec};

    static SPEC: Spec = Spec {
        name: "pnpm",
        folder: "node_modules",
        beside: "pnpm-lock.yaml",
        unless_beside: &[],
        import_beside: "package.json",
        bin_dirs: &[],
        locks: &[],
        portable: false,
        key_env: &[],
        key_env_like: |_| false,
        probes: &[],
        gates: &[],
        recipe: Some(Recipe {
            program: "pnpm",
            check: None,
            check_refused: Cause::BuildFailed,
            warm: &[],
            repair: &["install"],
            protect: &["pnpm-lock.yaml", "package.json"],
            env: &[],
            refuse_beside: &[],
            inputs: &[],
        }),
    };
    /// A recipe whose step fails.
    static SH: Spec = Spec {
        recipe: Some(Recipe {
            program: "sh",
            check: None,
            check_refused: Cause::BuildFailed,
            warm: &[&["-c", "exit 1"]],
            repair: &["install"],
            protect: &["pnpm-lock.yaml", "package.json"],
            env: &[],
            refuse_beside: &[],
            inputs: &[],
        }),
        ..SPEC
    };

    /// A host that starts no process, with a scratch folder or none: a repair that puts no copy back fails.
    struct NoHost(Option<std::path::PathBuf>);
    impl Host for NoHost {
        fn command(&self, _program: &str) -> std::io::Result<std::process::Command> {
            Err(std::io::ErrorKind::Unsupported.into())
        }
        fn deadline(&self) -> std::time::Instant {
            std::time::Instant::now()
        }
        fn scratch(&self) -> Option<std::path::PathBuf> {
            self.0.clone()
        }
    }

    fn project(name: &str) -> io::Result<PathBuf> {
        let root = std::env::temp_dir().canonicalize()?.join(format!("layr-pnpm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("node_modules/pkg"))?;
        std::fs::write(root.join("node_modules/pkg/index.js"), "whole")?;
        Ok(root)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut left: Vec<String> =
            std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
        left.sort();
        left
    }

    #[test]
    fn a_copy_cut_short_is_never_put_back() -> io::Result<()> {
        // A stop in the middle of the copy leaves only the part: the folder stays as it is.
        let root = project("part")?;
        std::fs::create_dir_all(root.join("node_modules.layr-prune.part/pkg"))?;
        assert_eq!(recover(&NoHost(None), &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "whole");
        assert!(!root.join("node_modules.layr-prune.part").exists());
        std::fs::remove_dir_all(root)
    }

    /// A part that cannot be removed (a read-only folder in it, for its owner) stops the step before the copy: no copy
    /// is made inside it, and the folder stays where it is.
    #[test]
    fn a_part_that_stays_stops_the_copy() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return Ok(()); // root removes entries of a read-only folder
        }
        let root = project("part-stays")?;
        std::fs::write(root.join("pnpm-lock.yaml"), "")?;
        let part = root.join("node_modules.layr-prune.part");
        std::fs::create_dir_all(part.join("ro/x"))?;
        std::fs::set_permissions(part.join("ro"), std::fs::Permissions::from_mode(0o555))?;
        let outcome = run(&NoHost(None), &SH, &root.join("node_modules"), Step::Warm, &Tools::new());
        std::fs::set_permissions(part.join("ro"), std::fs::Permissions::from_mode(0o755))?;
        assert!(matches!(&outcome, Outcome::Failed { problem, .. } if problem.detail.contains("cut short")), "{outcome:?}");
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "whole");
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn a_folder_that_an_interrupted_restore_moved_aside_goes_at_the_next_recovery() -> io::Result<()> {
        let root = project("leftover")?;
        std::fs::create_dir_all(root.join("node_modules.layr-broken/pkg"))?;
        assert_eq!(recover(&NoHost(None), &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        assert!(!root.join("node_modules.layr-broken").exists());
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "whole");
        // Nothing to put back, and no lockfile to install from: a repair fails.
        let failed = run(&NoHost(None), &SPEC, &root.join("node_modules"), Step::Repair, &Tools::new());
        assert!(failed.problem().is_some_and(|p| p.detail.contains("pnpm-lock.yaml")), "{failed:?}");
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn a_finished_copy_is_put_back_by_renames_and_leaves_nothing_behind() -> std::io::Result<()> {
        let root = project("restore")?;
        std::fs::create_dir_all(root.join("node_modules.layr-prune/pkg"))?;
        std::fs::write(root.join("node_modules.layr-prune/pkg/index.js"), "copy")?;
        std::fs::remove_file(root.join("node_modules/pkg/index.js"))?;
        // A finished copy goes back also without a lockfile (the interrupted install may have written it).
        assert_eq!(recover(&NoHost(None), &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "copy");
        assert_eq!(names(&root), ["node_modules"]);
        // Only into a folder named node_modules: another folder never gets the project's copy.
        std::fs::create_dir_all(root.join("node_modules.layr-prune/pkg"))?;
        std::fs::create_dir_all(root.join("dist"))?;
        assert!(recover(&NoHost(None), &SPEC, &root.join("dist")).is_err());
        assert!(run(&NoHost(None), &SPEC, &root.join("dist"), Step::Repair, &Tools::new()).problem().is_some());
        assert!(root.join("node_modules.layr-prune/pkg").exists() && root.join("node_modules/pkg/index.js").exists());
        std::fs::remove_dir_all(root)
    }

    /// A step or a recovery of another process on the project folder: nothing starts, the folder and its copy stay.
    #[test]
    fn a_step_of_another_process_holds_the_folder() -> io::Result<()> {
        let root = project("busy")?;
        std::fs::write(root.join("pnpm-lock.yaml"), "")?;
        std::fs::create_dir_all(root.join("node_modules.layr-prune/pkg"))?;
        let held = lock(&root).map_err(io::Error::other)?;
        // A child forked by another thread can keep this description open until exec.
        let inherited = held.0.try_clone()?;
        let outcome = run(&NoHost(None), &SH, &root.join("node_modules"), Step::Warm, &Tools::new());
        assert_eq!(outcome.problem().map(|p| p.cause), Some(Cause::StepBusy), "{outcome:?}");
        assert!(recover(&NoHost(None), &SPEC, &root.join("node_modules")).is_err());
        assert!(root.join("node_modules.layr-prune/pkg").is_dir() && root.join("node_modules/pkg/index.js").is_file());
        drop(held);
        assert_eq!(recover(&NoHost(None), &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        drop(inherited);
        std::fs::remove_dir_all(root)
    }

    /// A finished copy of an older layr (its scratch name names the project folder alone) goes back.
    #[test]
    fn the_copy_of_an_older_layr_goes_back() -> io::Result<()> {
        let root = project("legacy")?;
        let host = NoHost(Some(root.join("scratch")));
        let (legacy, _) = places(&host, &SPEC, &root, true);
        std::fs::create_dir_all(legacy.join("pkg"))?;
        std::fs::write(legacy.join("pkg/index.js"), "copy")?;
        assert_eq!(recover(&host, &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "copy");
        assert!(!legacy.exists());
        std::fs::remove_dir_all(root)
    }

    /// With a scratch folder on the folder's device, the copy lives there; the leftovers of both places go.
    #[test]
    fn a_copy_in_the_scratch_folder_is_put_back_and_the_leftovers_of_both_places_go() -> std::io::Result<()> {
        let root = project("scratch")?;
        let scratch = root.join("scratch");
        let host = NoHost(Some(scratch.clone()));
        let (copy_path, broken) = places(&host, &SPEC, &root, false);
        assert!(copy_path.starts_with(&scratch) && broken.starts_with(&scratch), "{}", copy_path.display());
        std::fs::create_dir_all(copy_path.join("pkg"))?;
        std::fs::write(copy_path.join("pkg/index.js"), "copy")?;
        for debris in [part_of(&copy_path), broken.clone(), root.join("node_modules.layr-broken")] {
            std::fs::create_dir_all(debris)?;
        }
        assert_eq!(recover(&host, &SPEC, &root.join("node_modules")), Ok(Restore::Uncertain));
        assert_eq!(std::fs::read_to_string(root.join("node_modules/pkg/index.js"))?, "copy");
        assert_eq!(names(&scratch), Vec::<String>::new());
        assert_eq!(names(&root), ["node_modules", "scratch"]);
        std::fs::remove_dir_all(root)
    }
}
