//! Line workspace locks and the queue of Git ref mirror updates for busy lines.
//!
//! Every write to a line's `.git` happens under that line's workspace lock. Commands that mirror
//! a ref into every line (push, fetch, land, close, a snap on `main`) must not wait for a sibling's
//! long snap or land. For a busy line they queue the update, and the lock holder applies the queue
//! before it releases the lock. A request names refs, never values: the holder writes the current
//! values from SQLite, so requests can be merged and applied in any order.

use crate::model::LineRecord;
use crate::repo::Repo;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;

/// A held line workspace lock. Dropping it applies queued ref mirror updates, then unlocks.
pub struct LineLock<'a> {
    file: Option<fs::File>,
    repo: &'a Repo,
    line: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct MirrorRequest {
    /// Refs to set to their SQLite value. Empty means every public ref.
    names: Vec<String>,
    /// Refs deleted in SQLite, each with the old targets a mirror may still hold.
    removed: Vec<(String, BTreeSet<String>)>,
}

impl<'a> LineLock<'a> {
    fn held(repo: &'a Repo, line: &str, file: fs::File) -> Self {
        let lock = Self { file: Some(file), repo, line: line.to_owned() };
        // A previous holder can have exited without applying the queue.
        lock.drain();
        lock
    }

    /// Whether every queued request was applied and removed.
    fn drain(&self) -> bool {
        let applied = self.repo.apply_ref_queue(&self.line);
        if let Err(e) = &applied {
            eprintln!("warning: queued Git refs not updated in line '{}': {e:#}", self.line);
        }
        applied.is_ok()
    }
}

impl Drop for LineLock<'_> {
    fn drop(&mut self) {
        let Some(mut file) = self.file.take() else { return };
        if std::thread::panicking() { return; }
        loop {
            let drained = self.drain();
            drop(file);
            // A request queued after the drain found this lock busy. Its writer saw the lock
            // held, so it relies on this check after unlocking. Another holder takes over if
            // the lock is busy again. After a failure the next holder retries, not this loop.
            if !drained || !self.repo.ref_queue_pending(&self.line) { return; }
            match self.repo.try_line_lock_file(&self.line) {
                Ok(Some(f)) => file = f,
                Ok(None) => return,
                Err(e) => {
                    eprintln!("warning: queued Git refs not updated in line '{}': {e:#}", self.line);
                    return;
                }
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
    fn try_line_lock_file(&self, line_name: &str) -> Result<Option<fs::File>> {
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
        if !self.ref_queue_pending(line_name) { return; }
        match self.try_line_lock_file(line_name) {
            Ok(Some(file)) => drop(LineLock::held(self, line_name, file)),
            Ok(None) => {}
            Err(e) => eprintln!("warning: queued Git refs not updated in line '{line_name}': {e:#}"),
        }
    }

    fn ref_queue_dir(&self, line_name: &str) -> PathBuf {
        self.line_workspace_lock_path(line_name).with_extension("refs")
    }

    /// Mirror refs into one line. Queue the update instead of waiting when the line is busy.
    pub(crate) fn mirror_line_refs_or_queue(&self, line_name: &str, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        if let Some(file) = self.try_line_lock_file(line_name)? {
            let lock = LineLock::held(self, line_name, file);
            return self.sync_line_refs_held(&lock, names, removed);
        }
        self.queue_ref_request(line_name, names, removed)?;
        // The holder can release between the first try and the queue write. Then nobody
        // else will apply the request, so take the lock now and apply it.
        if let Some(file) = self.try_line_lock_file(line_name)? {
            drop(LineLock::held(self, line_name, file));
        }
        Ok(())
    }

    fn sync_line_refs_held(&self, lock: &LineLock<'_>, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        let Some(line) = self.get_line(&lock.line)? else { return Ok(()) };
        self.sync_line_refs_unlocked(&line, names, removed, false, None)
    }

    fn queue_ref_request(&self, line_name: &str, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        let dir = self.ref_queue_dir(line_name);
        fs::create_dir_all(&dir)?;
        let req = MirrorRequest {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            removed: removed.iter().map(|(n, oids)| (n.clone(), oids.iter().cloned().collect())).collect(),
        };
        let id = uuid::Uuid::now_v7().simple().to_string();
        let tmp = dir.join(format!(".{id}.tmp"));
        fs::write(&tmp, serde_json::to_vec(&req)?)?;
        // Publish complete requests only, so a reader never sees a partial file.
        fs::rename(&tmp, dir.join(format!("{id}.json"))).with_context(|| format!("queue Git refs for line '{line_name}'"))?;
        Ok(())
    }

    fn queued_ref_requests(&self, line_name: &str) -> Result<Vec<PathBuf>> {
        let rd = match fs::read_dir(self.ref_queue_dir(line_name)) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut files = Vec::new();
        for entry in rd {
            let path = entry?.path();
            if path.extension().is_some_and(|x| x == "json") { files.push(path); }
        }
        files.sort();
        Ok(files)
    }

    fn ref_queue_pending(&self, line_name: &str) -> bool {
        // An unreadable queue directory is reported by the next drain under the lock.
        self.queued_ref_requests(line_name).is_ok_and(|f| !f.is_empty())
    }

    /// Apply queued requests. Call only while holding the line's workspace lock. Removes exactly
    /// the requests it read; a request queued meanwhile waits for the next drain.
    fn apply_ref_queue(&self, line_name: &str) -> Result<()> {
        let files = self.queued_ref_requests(line_name)?;
        if files.is_empty() { return Ok(()); }
        let mut all = false;
        let mut unreadable = false;
        let mut names = BTreeSet::new();
        let mut removed: BTreeMap<String, HashSet<String>> = BTreeMap::new();
        for f in &files {
            match fs::read(f).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<MirrorRequest>(&b)?)) {
                Ok(req) => {
                    all |= req.names.is_empty();
                    names.extend(req.names);
                    for (n, oids) in req.removed { removed.entry(n).or_default().extend(oids); }
                }
                // Without its removals the request can only set refs, never prune them.
                Err(_) => { all = true; unreadable = true; }
            }
        }
        let result = self.get_line(line_name).and_then(|line| match line {
            Some(line) => self.sync_queued(&line, all, &names, &removed),
            None => Ok(()),
        });
        // Failures are reported like a direct mirror update, which is not retried either.
        let mut stuck = None;
        for f in &files {
            if let Err(e) = fs::remove_file(f) && e.kind() != std::io::ErrorKind::NotFound { stuck = Some((f, e)); }
        }
        if unreadable { eprintln!("warning: unreadable queued Git ref request in line '{line_name}'; refs were set, none pruned"); }
        result?;
        match stuck {
            Some((f, e)) => Err(e).with_context(|| format!("remove applied request {}", f.display())),
            None => Ok(()),
        }
    }

    fn sync_queued(&self, line: &LineRecord, all: bool, names: &BTreeSet<String>, removed: &BTreeMap<String, HashSet<String>>) -> Result<()> {
        let names: Vec<&str> = if all { Vec::new() } else { names.iter().map(String::as_str).collect() };
        let removed: Vec<(String, HashSet<String>)> = removed.iter().map(|(n, o)| (n.clone(), o.clone())).collect();
        self.sync_line_refs_unlocked(line, &names, &removed, false, None)
    }
}
