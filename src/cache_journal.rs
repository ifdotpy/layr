//! The decision journal of the caches (docs/cache-overlays.md, section 25): what a cache operation decided when it fell
//! short of the warm, complete result, so that `layr doctor` can say it after the command ended. Core writes it, one
//! entry per affected folder and operation, with its reason code; a routine hit writes nothing.
//!
//! One JSON file per project in its metadata folder, rewritten whole under a lock. It keeps the newest `KEPT`
//! decisions: the window that doctor can show, a product rule that does not depend on the machine. A decision equal to
//! a kept one (all but its time and count) adds its count to it and becomes the newest.

use crate::fsutil;
use crate::store::Project;
use anyhow::{Context, Result};
use layr_adapter::{Cause, Pair, Problem, Restore};
use layr_types::LineId;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The decisions a project keeps: what doctor shows at most.
pub const KEPT: usize = 200;
const FILE: &str = "cache-journal.json";

/// The operation that decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Op {
    /// The build of a follow pass.
    Warm,
    Repair,
    /// A line takes caches when it is made (`line new`).
    Take,
    Relocate,
    Save,
    SourceTimes,
    /// A merge or a follow pass that moved the line's head.
    Merge,
    /// The byte limit of the cache storage (gc, the hourly pass).
    Limit,
    /// `gc --dedup`.
    Dedup,
}

/// What the operation did with the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// The build ran; its sweep fell short.
    Built,
    NotBuilt,
    /// The folder stays marked damaged: saves skip it until a repair succeeds.
    MarkedDamaged,
    Repaired,
    StartedCold,
    /// The folder kept its own output.
    KeptLive,
    NotSaved,
    /// Saved; new blobs of the cache are byte copies, not clones.
    Copied,
    /// Maintenance did not drop or share what it could have.
    Withheld,
    /// Files with other bytes than a cache saw keep newer times.
    NewerTimes,
    /// Setting the times failed: some files may have their new times, others not.
    TimesNotSet,
}

/// A kept decision about `folder` of `line`, or about the cache storage of the project (no line, no folder: gc and the
/// hourly pass). `overlay`: the overlay of the folder then, whose readers may see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, with = "line_id", skip_serializing_if = "Option::is_none")]
    pub line: Option<LineId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub overlay: Option<String>,
    /// The root state of that overlay: a removed overlay's successor of the same name has another one.
    pub overlay_root: Option<String>,
    pub op: Op,
    pub adapter: Option<String>,
    pub action: Action,
    pub restore: Option<Restore>,
    /// Why, if the operation fell short; how often the same decision came.
    pub cause: Option<Cause>,
    /// For a gate that refused: the operation, and the versions that wrote and read the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<Pair>,
    pub count: u32,
    /// Milliseconds since the epoch.
    pub at: i64,
}

impl Entry {
    /// A decision about `folder` (line-relative, `layr_fs_core::RelPath`) of the line `line` (its id); None for an id
    /// or folder that is not valid.
    pub fn new(line: &str, folder: &str, op: Op, action: Action, cause: Option<Cause>) -> Option<Entry> {
        layr_fs_core::RelPath::new(folder.as_bytes()).ok()?;
        let line = LineId::parse(line).ok()?;
        let at = crate::ids::now_ms();
        let (overlay, overlay_root, adapter, restore, count) = (None, None, None, None, 1);
        let (line, folder, pair) = (Some(line), Some(folder.into()), None);
        Some(Entry { line, folder, overlay, overlay_root, op, adapter, action, restore, cause, pair, count, at })
    }

    /// A decision about the cache storage of the project, for the readers of the cache overlay `name` (root `root`).
    pub fn storage(name: &str, root: String, op: Op, action: Action, cause: Cause) -> Entry {
        let (overlay, overlay_root) = (Some(name.to_owned()), Some(root));
        let (adapter, restore, cause, pair, count, at) = (None, None, Some(cause), None, 1, crate::ids::now_ms());
        Entry { line: None, folder: None, overlay, overlay_root, op, adapter, action, restore, cause, pair, count, at }
    }

    /// The decision with the reason of `problem` (None: no reason).
    pub fn with(self, problem: Option<&Problem>) -> Entry {
        Entry { cause: problem.map(|p| p.cause), pair: problem.and_then(|p| p.pair.clone()), ..self }
    }

    /// The same decision: it adds its count to a kept one.
    fn same(&self, other: &Entry) -> bool {
        Entry { at: other.at, count: other.count, ..self.clone() } == *other
    }

    /// One line for doctor and the terminal.
    pub fn text(&self) -> String {
        let when = chrono::DateTime::from_timestamp_millis(self.at).map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string());
        let (cause, count) = (self.cause.map_or("", Cause::code), self.count);
        let adapter = self.adapter.as_ref().map(|a| format!(" with {a}")).unwrap_or_default();
        let restore = self.restore.map(|r| format!(", restore {r:?}")).unwrap_or_default();
        let (folder, op, action) = (self.folder.as_deref().unwrap_or("cache storage"), self.op, self.action);
        let pair = self.pair.as_ref().map(|pair| format!(" ({})", pair.text())).unwrap_or_default();
        format!("[history {}] {folder}: {op:?}{adapter}: {action:?}{restore}: {cause}{pair} x{count}", when.unwrap_or_default())
    }
}

/// The kept decisions of the project whose metadata folder is `dir`, oldest first. No file: none yet. A file that
/// cannot be read or parsed is an error.
pub fn read(dir: &Path) -> Result<Vec<Entry>> {
    match std::fs::read(dir.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("the cache decision journal cannot be parsed"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).context("the cache decision journal cannot be read"),
    }
}

/// Adds `entry` under the journal's lock: an equal decision takes its counts and becomes the newest; past `KEPT` the
/// oldest go. A journal that cannot be parsed goes aside, and the history starts again.
fn record_in(dir: &Path, mut entry: Entry) -> Result<()> {
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("cache-journal.lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    let mut kept = match read(dir) {
        Err(e) if e.chain().any(|c| c.is::<serde_json::Error>()) => {
            std::fs::rename(dir.join(FILE), dir.join(format!("{FILE}.bad")))?;
            Vec::new()
        }
        other => other?,
    };
    if let Some(i) = kept.iter().position(|old| old.same(&entry)) {
        entry.count = entry.count.saturating_add(kept.remove(i).count);
    }
    kept.push(entry);
    kept.drain(..kept.len().saturating_sub(KEPT));
    fsutil::atomic_write(&dir.join(FILE), &serde_json::to_vec(&kept)?, 0o600)
}

/// Records `entry`; a failure is told on stderr with the decision: the decision stands, only its history is lost.
pub fn note(p: &Project, entry: Entry) {
    let shown = entry.text();
    if let Err(e) = record_in(&p.meta_dir(), entry) {
        eprintln!("layr: cache decision not recorded ({e:#}): {shown}");
    }
}

/// Records a decision about the cache storage of `repo` once for each of its cache overlays `names`: their readers may
/// see it.
pub fn note_storage<'a>(
    repo: &crate::repo::Repo,
    names: impl IntoIterator<Item = &'a str>,
    op: Op,
    action: Action,
    cause: Cause,
) {
    for name in names {
        match repo.need_overlay(name) {
            Ok(info) => note(&repo.p, Entry::storage(name, info.root, op, action, cause)),
            Err(e) => eprintln!("layr: cache decision not recorded ({e:#}): {name}: {op:?} {}", cause.code()),
        }
    }
}

/// The text form of a line id: stored as text, parsed again on read.
mod line_id {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(id: &Option<layr_types::LineId>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&id.map(|id| id.to_string()).unwrap_or_default())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<layr_types::LineId>, D::Error> {
        let text = String::deserialize(d)?;
        layr_types::LineId::parse(&text).map(Some).map_err(|_| serde::de::Error::custom(format!("not a line id: {text}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "01a22a9c-3e95-7305-8adb-03a5566c3247";

    fn entry(folder: &str, cause: Cause, restore: Option<Restore>) -> Result<Entry> {
        let entry = Entry::new(LINE, folder, Op::Warm, Action::NotBuilt, Some(cause)).context("a valid entry")?;
        Ok(Entry { restore, ..entry })
    }

    fn tempdir(name: &str) -> Result<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("layr-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn folders(dir: &Path) -> Result<Vec<(String, u32)>> {
        Ok(read(dir)?.into_iter().map(|e| (e.folder.unwrap_or_default(), e.count)).collect())
    }

    #[test]
    fn equal_decisions_add_up_and_others_stay_apart() -> Result<()> {
        let dir = tempdir("coalesce")?;
        record_in(&dir, entry("target", Cause::BuildFailed, Some(Restore::NotNeeded))?)?;
        record_in(&dir, entry("node_modules", Cause::BuildFailed, Some(Restore::Confirmed))?)?;
        record_in(&dir, entry("node_modules", Cause::BuildFailed, Some(Restore::Uncertain))?)?;
        record_in(&dir, entry("target", Cause::BuildFailed, Some(Restore::NotNeeded))?)?;
        let want = [("node_modules".to_string(), 1), ("node_modules".to_string(), 1), ("target".to_string(), 2)];
        assert_eq!(folders(&dir)?, want, "the repeat adds up and is the newest; another restore stays apart");
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn the_window_keeps_the_newest_and_a_refreshed_old_decision() -> Result<()> {
        let dir = tempdir("window")?;
        for i in 0..KEPT {
            record_in(&dir, entry(&format!("f{i}"), Cause::BuildFailed, None)?)?;
        }
        record_in(&dir, entry("f0", Cause::BuildFailed, None)?)?;
        record_in(&dir, entry("new", Cause::BuildFailed, None)?)?;
        let names: Vec<String> = folders(&dir)?.into_iter().map(|(f, _)| f).collect();
        assert_eq!(names.len(), KEPT);
        assert!(names.contains(&"f0".to_string()) && !names.contains(&"f1".to_string()), "the oldest went");
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn concurrent_writers_lose_no_decision() -> Result<()> {
        let dir = tempdir("concurrent")?;
        std::thread::scope(|s| -> Result<()> {
            let writers: Vec<_> = (0..8)
                .map(|t| {
                    let dir = &dir;
                    s.spawn(move || -> Result<()> {
                        for _ in 0..10 {
                            record_in(dir, entry(&format!("f{t}"), Cause::BuildFailed, None)?)?;
                        }
                        Ok(())
                    })
                })
                .collect();
            for writer in writers {
                writer.join().map_err(|_| anyhow::anyhow!("a writer panicked"))??;
            }
            Ok(())
        })?;
        let kept = folders(&dir)?;
        assert!(kept.len() == 8 && kept.iter().all(|(_, n)| *n == 10), "{kept:?}");
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn a_corrupt_journal_is_an_error_to_read_and_goes_aside_at_the_next_write() -> Result<()> {
        let dir = tempdir("corrupt")?;
        std::fs::write(dir.join(FILE), b"[{\"truncated")?;
        assert!(read(&dir).is_err());
        record_in(&dir, entry("target", Cause::BuildFailed, None)?)?;
        assert_eq!(read(&dir)?.len(), 1);
        assert_eq!(std::fs::read(dir.join(format!("{FILE}.bad")))?, b"[{\"truncated");
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[test]
    fn ids_and_folders_are_validated() -> Result<()> {
        assert!(Entry::new("not-a-uuid", "target", Op::Warm, Action::Built, None).is_none());
        for bad in ["", "/abs", "../up", "a/../b", "a//b", "a/"] {
            assert!(Entry::new(LINE, bad, Op::Warm, Action::Built, None).is_none(), "{bad}");
        }
        let e = entry("web/node_modules", Cause::BuildFailed, None)?;
        let text = serde_json::to_string(&vec![e.clone()])?;
        assert_eq!(serde_json::from_str::<Vec<Entry>>(&text)?, vec![e]);
        assert!(serde_json::from_str::<Vec<Entry>>(&text.replace(LINE, "x")).is_err());
        // A decision about the cache storage has no line and no folder; it reads back as written.
        let storage = Entry::storage("target", "root".into(), Op::Limit, Action::Withheld, Cause::LimitUncertain);
        let text = serde_json::to_string(&vec![storage.clone()])?;
        assert!(!text.contains("\"line\"") && !text.contains("\"folder\""), "{text}");
        assert_eq!(serde_json::from_str::<Vec<Entry>>(&text)?, vec![storage]);
        Ok(())
    }
}
