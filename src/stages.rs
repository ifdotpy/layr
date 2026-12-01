//! Staging folders of tree operations. An APFS or btrfs driver makes a tree in a staging folder next to its
//! destination (`.layr-apfs-held-<id>`, `.layr-fs-held-<id>`) and moves it out when it is complete. The process
//! holds an exclusive `flock` on the folder while it uses it. A process that a signal or a full disk stopped leaves
//! the folder with a partial tree in it (one build of a cache state from the object store needed 40 GiB, 2026-11-28).
//! `gc` removes each staging folder whose lock nobody holds (`stale`).
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The prefix of an APFS staging folder.
pub(crate) const APFS: &str = ".layr-apfs-held-";
/// The prefix of a btrfs staging folder.
pub(crate) const BTRFS: &str = ".layr-fs-held-";
/// Staging folders of layr versions before the lock: no lock tells that the process is gone.
const UNHELD: [&str; 2] = [".layr-apfs-", ".layr-fs-"];

/// A held folder whose lock is free is stale after this time (the creator takes the lock right after `mkdir`).
const HELD_GRACE: Duration = Duration::from_secs(10 * 60);
/// A folder of an older version is stale after this time: such a process takes no lock.
const UNHELD_GRACE: Duration = Duration::from_secs(24 * 3600);

/// Take the lock of the staging folder `dir` for as long as the descriptor is open.
pub(crate) fn hold(dir: &File) -> rustix::io::Result<()> {
    rustix::fs::flock(dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
}

/// The staging folders in `dir` that no process uses: the lock is free, and the folder is older than the grace time
/// of its kind.
pub(crate) fn stale(dir: &Path, now: SystemTime) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let grace = if name.starts_with(APFS) || name.starts_with(BTRFS) {
            HELD_GRACE
        } else if UNHELD.iter().any(|p| name.starts_with(p)) {
            UNHELD_GRACE
        } else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_dir() {
            continue;
        }
        let age = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).unwrap_or_default();
        if age < grace {
            continue;
        }
        let Ok(file) = File::open(&path) else { continue };
        // A free lock: no process holds the folder. The lock goes with `file` at the end of the loop step.
        if hold(&file).is_ok() {
            out.push(path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aged(path: &Path, by: Duration) -> std::io::Result<()> {
        File::open(path)?.set_modified(SystemTime::now() - by)
    }

    #[test]
    fn only_old_folders_that_no_process_holds_are_stale() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("layr-stages-{}", crate::ids::new_id()));
        std::fs::create_dir(&root)?;
        let dir = root.as_path();
        let held = dir.join(format!("{APFS}a"));
        let free = dir.join(format!("{BTRFS}b"));
        let young = dir.join(format!("{APFS}c"));
        let old_version = dir.join(".layr-apfs-0123");
        let old_version_young = dir.join(".layr-fs-4567");
        let other = dir.join(".layr-write-1");
        for p in [&held, &free, &young, &old_version, &old_version_young, &other] {
            std::fs::create_dir(p)?;
        }
        let lock = File::open(&held)?;
        hold(&lock)?;
        for p in [&held, &free, &other] {
            aged(p, Duration::from_secs(3600))?;
        }
        aged(&old_version, Duration::from_secs(25 * 3600))?;
        aged(&old_version_young, Duration::from_secs(3600))?;
        let mut found = stale(dir, SystemTime::now());
        found.sort();
        let mut wanted = vec![old_version.clone(), free.clone()];
        wanted.sort();
        assert_eq!(found, wanted);
        drop(lock);
        // A process that another test of this binary starts can hold the descriptor until it execs (the unit
        // check on linux-aarch64 failed here once, 2026-12-01), so the release shows within a short time.
        let mut found = stale(dir, SystemTime::now());
        for _ in 0..100 {
            if found.contains(&held) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            found = stale(dir, SystemTime::now());
        }
        assert!(found.contains(&held), "a released lock makes the folder stale");
        assert!(!found.contains(&young) && !found.contains(&other) && !found.contains(&old_version_young));
        std::fs::remove_dir_all(&root)
    }
}
