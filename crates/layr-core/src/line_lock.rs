//! Line workspace locks and the queue of Git ref mirror updates for busy lines.
//!
//! Every write to a line's `.git` happens under that line's workspace lock. Commands that mirror
//! a ref into every line (push, fetch, land, close, a snap on `main`) must not wait for a sibling's
//! long snap or land. For a busy line they queue the update, and the lock holder applies the queue
//! before it releases the lock. A request names refs, never values: the holder writes the current
//! values from SQLite, so requests can be merged and applied in any order.

use crate::repo::Repo;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

/// A held line workspace lock. Dropping it applies queued ref mirror updates, then unlocks.
pub struct LineLock<'a> {
    file: Option<fs::File>,
    repo: &'a Repo,
    line: String,
    /// Requests this lock already tried to apply. Only new ones justify locking again.
    attempted: HashSet<PathBuf>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MirrorRequest {
    /// Refs to set to their SQLite value. Empty means every public ref.
    names: Vec<String>,
    /// Refs deleted in SQLite, each with the old targets a mirror may still hold.
    removed: Vec<(String, BTreeSet<String>)>,
}

impl<'a> LineLock<'a> {
    /// Take ownership of a locked file. Dropping it applies the queue once.
    fn new(repo: &'a Repo, line: &str, file: fs::File) -> Self {
        Self { file: Some(file), repo, line: line.to_owned(), attempted: HashSet::new() }
    }

    fn held(repo: &'a Repo, line: &str, file: fs::File) -> Self {
        let mut lock = Self::new(repo, line, file);
        // A previous holder can have exited without applying the queue.
        lock.drain();
        lock
    }

    /// Whether the queued refs were synced. Requests stay queued when they were not.
    fn drain(&mut self) -> bool {
        let applied = self.repo.apply_ref_queue(&self.line, &mut self.attempted);
        if let Err(e) = &applied { eprintln!("warning: queued Git refs not updated in line '{}': {e:#}", self.line); }
        applied.is_ok()
    }
}

impl Drop for LineLock<'_> {
    fn drop(&mut self) {
        let Some(mut file) = self.file.take() else { return };
        // Unlock explicitly: a child forked by another thread can share this descriptor, and
        // closing ours alone would keep the lock held until that child execs.
        if std::thread::panicking() { return drop(file.unlock()); }
        loop {
            let synced = self.drain();
            let _ = file.unlock();
            drop(file);
            // A request queued after the drain found this lock busy. Its writer saw the lock
            // held, so it relies on this check after unlocking. Another holder takes over if
            // the lock is busy again. After a failed sync the next holder retries, not this loop.
            if !synced || !self.repo.new_ref_requests(&self.line, &self.attempted) { return; }
            match self.repo.try_line_lock_file(&self.line) {
                Ok(Some(f)) => file = f,
                Ok(None) => return,
                Err(e) => return eprintln!("warning: queued Git refs not updated in line '{}': {e:#}", self.line),
            }
        }
    }
}

impl Repo {
    pub fn lock_line_workspace(&self, line_name: &str) -> Result<LineLock<'_>> {
        let file = Self::lock_file_path(&self.line_workspace_lock_path(line_name), &format!("line workspace '{line_name}'"))?;
        Ok(LineLock::held(self, line_name, file))
    }

    /// During host startup a concurrent CLI can itself be waiting for the host.
    pub fn try_lock_line_workspace(&self, line_name: &str) -> Result<LineLock<'_>> {
        match self.try_line_lock_file(line_name)? {
            Some(file) => Ok(LineLock::held(self, line_name, file)),
            None => anyhow::bail!("line workspace '{line_name}' is busy"),
        }
    }

    /// `None` when another process or file handle holds the lock.
    pub(crate) fn try_line_lock_file(&self, line_name: &str) -> Result<Option<fs::File>> {
        let file = Self::open_lock_file(&self.line_workspace_lock_path(line_name))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("lock line workspace '{line_name}'")),
        }
    }

    /// Apply refs queued for a line whose holder exited without applying them (for example a
    /// crash or an older Layr). Never waits: a current holder applies them on release.
    pub(crate) fn apply_queued_refs_if_idle(&self, line_name: &str) {
        if !self.new_ref_requests(line_name, &HashSet::new()) { return; }
        match self.try_line_lock_file(line_name) {
            Ok(Some(file)) => drop(LineLock::new(self, line_name, file)),
            Ok(None) => {}
            Err(e) => eprintln!("warning: queued Git refs not updated in line '{line_name}': {e:#}"),
        }
    }

    pub(crate) fn ref_queue_dir(&self, line_name: &str) -> PathBuf {
        self.line_workspace_lock_path(line_name).with_extension("refs")
    }

    /// Mirror refs into one line. Queue the update instead of waiting when the line is busy.
    pub(crate) fn mirror_line_refs_or_queue(&self, line_name: &str, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        if let Some(file) = self.try_line_lock_file(line_name)? {
            let _lock = LineLock::held(self, line_name, file);
            let Some(line) = self.get_line(line_name)? else { return Ok(()) };
            // A removed ref can be re-created before this update runs: its old target may be replaced.
            let old: BTreeMap<_, _> = removed.iter().cloned().collect();
            return self.sync_line_refs_unlocked(&line, names, removed, false, Some(&old));
        }
        self.queue_ref_request(line_name, names, removed)?;
        // The holder can release between the first try and the queue write. Then nobody
        // else will apply the request, so take the lock now and apply it.
        if let Some(file) = self.try_line_lock_file(line_name)? { drop(LineLock::new(self, line_name, file)); }
        Ok(())
    }

    pub(crate) fn queue_ref_request(&self, line_name: &str, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        let req = MirrorRequest {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            removed: removed.iter().map(|(n, oids)| (n.clone(), oids.iter().cloned().collect())).collect(),
        };
        // Atomic publication: a reader never sees a partial request.
        let path = self.ref_queue_dir(line_name).join(format!("{}.json", uuid::Uuid::now_v7().simple()));
        layr_objects::fsutil::write_file_atomic(&path, &serde_json::to_vec(&req)?, "refs", None, false)
    }

    fn queued_ref_requests(&self, line_name: &str) -> Result<Vec<PathBuf>> {
        let dir = self.ref_queue_dir(line_name);
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        let mut files = Vec::new();
        for entry in rd {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "json") { files.push(path); }
        }
        files.sort();
        Ok(files)
    }

    /// Whether requests other than `attempted` are queued. An unreadable queue counts, so a
    /// drain under the lock reports the error.
    fn new_ref_requests(&self, line_name: &str, attempted: &HashSet<PathBuf>) -> bool {
        self.queued_ref_requests(line_name).map_or(true, |f| f.iter().any(|p| !attempted.contains(p)))
    }

    /// Apply queued requests. Call only while holding the line's workspace lock. Requests are
    /// removed only after their refs were synced; a request queued meanwhile waits for the next
    /// drain. An `Err` means nothing was synced and every request is still queued.
    fn apply_ref_queue(&self, line_name: &str, attempted: &mut HashSet<PathBuf>) -> Result<()> {
        let files = self.queued_ref_requests(line_name)?;
        if files.is_empty() { return Ok(()); }
        attempted.extend(files.iter().cloned());
        let (mut all, mut names, mut removed) = (false, BTreeSet::new(), BTreeMap::<String, HashSet<String>>::new());
        let (mut read, mut corrupt) = (Vec::new(), Vec::new());
        for f in files {
            let bytes = match fs::read(&f) {
                Ok(b) => b,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("read {}", f.display())),
            };
            match serde_json::from_slice::<MirrorRequest>(&bytes) {
                Ok(req) => {
                    all |= req.names.is_empty();
                    names.extend(req.names);
                    for (n, oids) in req.removed { removed.entry(n).or_default().extend(oids); }
                }
                // Without its removals the request can only set refs, never prune them.
                Err(e) => { all = true; corrupt.push((f.clone(), e)); }
            }
            read.push(f);
        }
        if let Some(line) = self.get_line(line_name)? {
            let names: Vec<&str> = if all { Vec::new() } else { names.iter().map(String::as_str).collect() };
            let pruned: Vec<_> = removed.iter().map(|(n, o)| (n.clone(), o.clone())).collect();
            // A ref deleted and then re-created still held an old target that the new owner
            // never wrote. The queued removal proves Layr wrote it, so it may be replaced.
            self.sync_line_refs_unlocked(&line, &names, &pruned, false, Some(&removed))?;
        }
        for (f, e) in &corrupt { eprintln!("warning: dropped corrupt queued Git ref request {}: {e}; refs were set, none pruned", f.display()); }
        for f in &read {
            if let Err(e) = fs::remove_file(f) && e.kind() != ErrorKind::NotFound {
                eprintln!("warning: applied queued Git ref request {} not removed: {e}", f.display());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CommitOptions;
    use std::path::Path;

    struct Fx { home: PathBuf, repo: Repo }
    impl Drop for Fx { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.home); } }

    fn fx() -> Fx {
        let home = std::env::temp_dir().join(format!("layr2-line-lock-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "demo").unwrap();
        Fx { home, repo }
    }

    fn snap(repo: &Repo, line: &str, file: &str, body: &str) -> String {
        let path = Path::new(&repo.get_line(line).unwrap().unwrap().path).join(file);
        fs::write(path, body).unwrap();
        repo.commit(line, CommitOptions { message: format!("{line} {file}"), ..Default::default() }).unwrap().last().unwrap().oid.clone()
    }

    /// A mirror ref of a line, read through Git, or `None` when absent.
    fn git_ref(repo: &Repo, line: &str, name: &str) -> Option<String> {
        let path = repo.get_line(line).unwrap().unwrap().path;
        let out = std::process::Command::new("git").current_dir(path).args(["rev-parse", "--verify", "-q", name]).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn queued(repo: &Repo, line: &str) -> usize { repo.queued_ref_requests(line).unwrap().len() }

    /// A raw holder: keeps the lock without the guard's drain, like another process or a crash.
    fn hold(repo: &Repo, line: &str) -> fs::File { repo.try_line_lock_file(line).unwrap().unwrap() }

    fn setup() -> (Fx, String) {
        let f = fx();
        let base = snap(&f.repo, "main", "a.txt", "base");
        f.repo.line_fork("main", "busy").unwrap();
        (f, base)
    }

    #[test]
    fn a_request_left_by_a_crashed_holder_is_applied_by_the_next_lock_taker() {
        let (f, base) = setup();
        let raw = hold(&f.repo, "busy");
        let next = snap(&f.repo, "main", "a.txt", "next");
        assert_eq!(queued(&f.repo, "busy"), 1);
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/main").unwrap(), base);
        raw.unlock().unwrap();
        drop(raw); // The holder exits without applying the queue.
        assert_eq!(queued(&f.repo, "busy"), 1);
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/main").unwrap(), next);
        assert_eq!(queued(&f.repo, "busy"), 0);
    }

    #[test]
    fn status_applies_the_queue_of_an_idle_line_and_never_waits_for_a_busy_one() {
        let (f, _) = setup();
        let raw = hold(&f.repo, "busy");
        let next = snap(&f.repo, "main", "a.txt", "next");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| { f.repo.repair_pending_workspace("busy").unwrap(); tx.send(()).unwrap(); });
            rx.recv_timeout(std::time::Duration::from_secs(30)).expect("status waited for the busy line");
        });
        assert_eq!(queued(&f.repo, "busy"), 1);
        raw.unlock().unwrap();
        drop(raw);
        f.repo.repair_pending_workspace("busy").unwrap();
        assert_eq!(queued(&f.repo, "busy"), 0);
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/main").unwrap(), next);
    }

    #[test]
    fn a_corrupt_request_is_dropped_only_after_the_other_refs_are_synced() {
        let (f, _) = setup();
        let raw = hold(&f.repo, "busy");
        let next = snap(&f.repo, "main", "a.txt", "next");
        let bad = f.repo.ref_queue_dir("busy").join("00000000000000000000000000000000.json");
        fs::write(&bad, b"{not json").unwrap();
        raw.unlock().unwrap();
        drop(raw);
        // A line whose Git mirror cannot be synced keeps every request, the corrupt one too.
        let git = Path::new(&f.repo.get_line("busy").unwrap().unwrap().path).join(".git");
        let moved = git.with_file_name("git-away");
        fs::rename(&git, &moved).unwrap();
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(queued(&f.repo, "busy"), 2);
        fs::rename(&moved, &git).unwrap();
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(queued(&f.repo, "busy"), 0);
        assert!(!bad.exists());
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/main").unwrap(), next);
    }

    #[test]
    fn requests_for_a_closed_line_are_discarded() {
        let (f, _) = setup();
        f.repo.line_delete("busy", false).unwrap();
        // An older Layr can close a line without applying its queue.
        f.repo.queue_ref_request("busy", &["refs/heads/main"], &[]).unwrap();
        assert_eq!(queued(&f.repo, "busy"), 1);
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(queued(&f.repo, "busy"), 0);
    }

    #[test]
    fn a_ref_closed_and_recreated_while_the_line_was_busy_gets_the_new_target() {
        let f = fx();
        let base = snap(&f.repo, "main", "a.txt", "base");
        f.repo.line_fork("main", "doomed").unwrap();
        let old = snap(&f.repo, "doomed", "b.txt", "doomed work");
        f.repo.line_fork("main", "busy").unwrap();
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/doomed").unwrap(), old);
        let raw = hold(&f.repo, "busy");
        f.repo.line_delete("doomed", false).unwrap();
        f.repo.line_fork("main", "doomed").unwrap();
        raw.unlock().unwrap();
        drop(raw);
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/doomed").unwrap(), base);
        assert_eq!(queued(&f.repo, "busy"), 0);
    }

    #[test]
    fn a_ref_recreated_before_the_close_reaches_an_idle_line_gets_the_new_target() {
        let f = fx();
        let base = snap(&f.repo, "main", "a.txt", "base");
        f.repo.line_fork("main", "doomed").unwrap();
        let old = snap(&f.repo, "doomed", "b.txt", "doomed work");
        f.repo.line_fork("main", "idle").unwrap();
        assert_eq!(git_ref(&f.repo, "idle", "refs/heads/doomed").unwrap(), old);
        // The close commits, and the name is reused before its fan-out runs.
        let pruned = f.repo.line_delete_returning_ref("doomed", false).unwrap();
        f.repo.line_fork("main", "doomed").unwrap();
        f.repo.prune_closed_line_ref(pruned);
        assert_eq!(git_ref(&f.repo, "idle", "refs/heads/doomed").unwrap(), base);
    }

    #[test]
    fn applying_a_request_twice_changes_nothing_more() {
        let (f, _) = setup();
        let raw = hold(&f.repo, "busy");
        let next = snap(&f.repo, "main", "a.txt", "next");
        f.repo.queue_ref_request("busy", &["refs/heads/main"], &[]).unwrap();
        raw.unlock().unwrap();
        drop(raw);
        drop(f.repo.lock_line_workspace("busy").unwrap());
        f.repo.queue_ref_request("busy", &["refs/heads/main"], &[]).unwrap();
        drop(f.repo.lock_line_workspace("busy").unwrap());
        assert_eq!(git_ref(&f.repo, "busy", "refs/heads/main").unwrap(), next);
        assert_eq!(queued(&f.repo, "busy"), 0);
    }
}
