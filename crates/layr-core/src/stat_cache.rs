//! Racy-safe `stat_cache` for native workspace scans: a file whose stat matches a settled entry is
//! not read again. An entry is settled when its `ctime` is older than a reading of the filesystem
//! clock taken before the scan, so any later change gets a different `ctime`.

use crate::{
    model::{LineRecord, WriteActivity, now_unix},
    repo::{FlatFile, Repo},
};
use anyhow::Result;
use layr_objects::{
    GitHashAlgo, GitObjKind, GitOid,
    cost::{self, Cost},
    fsutil::{self, FileStatKey},
    git_hash_with, hash_git_blob_open_with,
};
use rusqlite::{Connection, OptionalExtension, Result as SqlResult, Row, Transaction, params, params_from_iter, types::Value};
use serde_json::to_string;
use std::{collections::HashMap, fs::Metadata, io::Read, path::Path};
#[cfg(unix)]
use std::{
    fs::File,
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
};

/// Per-row version bit encoded in `stat_cache.mode` (above the `0o777` permission bits).
/// Every post-upgrade row written with `F_SETLEASE` live-writer verification carries this bit;
/// legacy rows written without lease checks (`mode <= 0o777`) are ignored on every lookup path.
const STAT_MODE_LEASE_V1: i64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatEntry {
    dev: i64,
    ino: i64,
    size: i64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    mode: i64,
    pub(crate) git_oid: String,
}

impl StatEntry {
    pub(crate) fn from_row(r: &Row<'_>) -> SqlResult<(String, Self)> {
        Ok((
            r.get(0)?,
            Self {
                dev: r.get(1)?,
                ino: r.get(2)?,
                size: r.get(3)?,
                mtime_sec: r.get(4)?,
                mtime_nsec: r.get(5)?,
                ctime_sec: r.get(6)?,
                ctime_nsec: r.get(7)?,
                mode: r.get::<_, i64>(8)? & 0o777,
                git_oid: r.get(9)?,
            },
        ))
    }

    pub(crate) fn from_key(k: FileStatKey, mode: u32, git_oid: String) -> Self {
        Self {
            dev: k.dev as i64,
            ino: k.ino as i64,
            size: k.size as i64,
            mtime_sec: k.mtime_secs,
            mtime_nsec: k.mtime_nanos as i64,
            ctime_sec: k.ctime_secs,
            ctime_nsec: k.ctime_nanos,
            mode: (mode & 0o777) as i64,
            git_oid,
        }
    }

    pub(crate) fn from_meta(meta: &Metadata, git_oid: String) -> Self {
        #[cfg(unix)]
        let mode = meta.permissions().mode() & 0o777;
        #[cfg(not(unix))]
        let mode = 0o644;
        Self::from_key(FileStatKey::of(meta), mode, git_oid)
    }

    pub(crate) fn mode(&self) -> u32 {
        self.mode as u32
    }

    pub(crate) fn same_inode_identity(&self, cur: &Self) -> bool {
        self.dev == cur.dev
            && self.ino == cur.ino
            && self.size == cur.size
            && ((self.mode & 0o111) != 0) == ((cur.mode & 0o111) != 0)
    }

    /// Whether every later change to the file gets a different `ctime`. A stat is cached, and a
    /// cached one is used, only when this holds for the current stat.
    pub(crate) fn settled(&self, fence: &StatFence) -> bool {
        fence.dev == self.dev
            && self.mtime_sec > 0
            && self.ctime_sec > 0
            && (0..1_000_000_000).contains(&self.ctime_nsec)
            && (self.ctime_sec, self.ctime_nsec) < fence.before
    }

    pub(crate) fn matches(&self, cur: &Self) -> bool {
        self.same_inode_identity(cur)
            && (self.mtime_sec, self.mtime_nsec, self.ctime_sec, self.ctime_nsec)
                == (cur.mtime_sec, cur.mtime_nsec, cur.ctime_sec, cur.ctime_nsec)
    }
}

/// The cutoff for using and storing stats in one workspace scan. A change after the scan starts
/// gets a `ctime` at or after `before`, so a stat with an older `ctime` cannot hide it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatFence {
    dev: i64,
    before: (i64, i64),
}

impl StatFence {
    /// Read the filesystem clock before the scan stats any file. `None` when `ctime` on the
    /// workspace filesystem is not trusted. Without a clock reading, the cutoff is the start of the
    /// previous whole second. With `advance`, wait for the clock to move past its current tick,
    /// so that every file written before the call is settled.
    pub(crate) fn read(root: &Path, advance: bool) -> Option<Self> {
        let dev = trusted_device(root)?;
        Some(clock_marker(root, dev, advance).map_or_else(|| Self::coarse(dev), |before| Self { dev, before }))
    }

    /// The whole-second cutoff, for scans that do not read the filesystem clock.
    pub(crate) fn coarse(dev: i64) -> Self {
        Self { dev, before: (now_unix().saturating_sub(1), 0) }
    }
}

/// Read the filesystem clock on a single-link regular gitfile, or on `.git/layr-clock` if `.git`
/// is a real directory and `layr-clock` a regular file, both on the workspace device. Both are
/// opened without following links, `layr-clock` only for reading, and created (exclusively) only
/// when missing, so a planted link, FIFO or swapped `.git` is never written through.
pub(crate) fn clock_marker(root: &Path, dev: i64, advance: bool) -> Option<(i64, i64)> {
    #[cfg(unix)]
    {
        use io::Error;
        use libc::{
            EEXIST, ENOENT, O_CLOEXEC, O_CREAT, O_EXCL, O_NOFOLLOW, O_NONBLOCK, O_RDONLY, O_WRONLY, c_uint, close, openat,
        };
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::OpenOptionsExt;
        let dir = File::options().read(true).custom_flags(O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC).open(root.join(".git")).ok()?;
        let meta = dir.metadata().ok()?;
        let file = if meta.is_file() && meta.nlink() == 1 {
            dir
        } else {
            if !meta.is_dir() || meta.dev() as i64 != dev {
                return None;
            }
            let name = c"layr-clock";
            // SAFETY: `dir` is an open directory descriptor and `name` is NUL-terminated.
            let open_ro = || unsafe { openat(dir.as_raw_fd(), name.as_ptr(), O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC) };
            let mut fd = open_ro();
            if fd < 0 && Error::last_os_error().raw_os_error() == Some(ENOENT) {
                let flags = O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC;
                // SAFETY: as above; the mode is passed as the variadic `c_uint` that `openat` expects.
                let created = unsafe { openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o644 as c_uint) };
                if created >= 0 {
                    // SAFETY: `created` is a descriptor this call owns.
                    unsafe { close(created) };
                } else if Error::last_os_error().raw_os_error() != Some(EEXIST) {
                    return None;
                }
                fd = open_ro();
            }
            if fd < 0 {
                return None;
            }
            // SAFETY: `fd` is a fresh descriptor that nothing else owns.
            unsafe { File::from_raw_fd(fd) }
        };
        let fm = file.metadata().ok()?;
        if !fm.is_file() || fm.dev() as i64 != dev {
            return None;
        }
        let read = || {
            fsutil::ctime_marker(&file)
                .filter(|m| m.dev as i64 == dev && (0..1_000_000_000).contains(&m.ctime_nanos))
                .map(|m| (m.ctime_secs, m.ctime_nanos))
        };
        let start = read()?;
        if !advance {
            return Some(start);
        }
        fsutil::poll_clock_advance(start, read)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, dev, advance);
        None
    }
}

pub(crate) fn trusted_device(root: &Path) -> Option<i64> {
    #[cfg(unix)]
    if fsutil::path_has_trusted_ctime(root) {
        return Some(root.metadata().ok()?.dev() as i64);
    }
    let _ = root;
    None
}

impl Repo {
    pub(crate) fn load_stat_cache(&self, line_name: &str, fence: Option<StatFence>) -> HashMap<String, StatEntry> {
        if fence.is_none() {
            return HashMap::new();
        }
        match self.db.query_vec(
            "SELECT path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid \
             FROM stat_cache WHERE line_name = ?1 AND (mode & ?2) != 0",
            params![line_name, STAT_MODE_LEASE_V1],
            StatEntry::from_row,
        ) {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                eprintln!("warning: cannot read the stat cache of line '{line_name}', so every file is hashed: {e:#}");
                HashMap::new()
            }
        }
    }

    /// Single-path lease-verified `stat_cache` lookup used by sibling overlap probes.
    pub(crate) fn lookup_stat_entry_conn(conn: &Connection, line_name: &str, rel: &str) -> Result<Option<StatEntry>> {
        Ok(conn
            .prepare_cached(
                "SELECT path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid \
                 FROM stat_cache WHERE line_name = ?1 AND path = ?2 AND (mode & ?3) != 0",
            )?
            .query_row(params![line_name, rel, STAT_MODE_LEASE_V1], StatEntry::from_row)
            .optional()?
            .map(|(_, entry)| entry))
    }

    /// Fast `lstat`-only lookup in `stat_cache` (zero extra syscalls on cache hits).
    pub(crate) fn stat_cache_hit(
        algo: GitHashAlgo,
        meta: &Metadata,
        rel: &str,
        stat_map: &HashMap<String, StatEntry>,
        fence: Option<StatFence>,
    ) -> Option<(u32, GitOid)> {
        let stat = StatEntry::from_meta(meta, String::new());
        let settled = meta.is_file() && fence.is_some_and(|f| stat.settled(&f));
        if settled
            && let Some(e) = stat_map.get(rel).filter(|e| e.matches(&stat))
            && let Ok(oid) = GitOid::from_hex(&e.git_oid)
            && oid.algo() == algo
        {
            return Some((stat.mode(), oid));
        }
        None
    }

    /// Hash one workspace file after a `stat_cache` miss. When `fence` allows caching, verifies
    /// `file_has_no_live_writer` (`F_SETLEASE`) and unchanged `fstat` across the read so a process
    /// holding an active writable `MAP_SHARED` mapping cannot poison `stat_cache`.
    pub(crate) fn hash_workspace_file_with(
        algo: GitHashAlgo,
        path: &Path,
        meta: &Metadata,
        fence: Option<StatFence>,
        keep_bytes: bool,
    ) -> Result<(u32, GitOid, Option<Vec<u8>>, Option<StatEntry>)> {
        let stat = StatEntry::from_meta(meta, String::new());
        let settled = meta.is_file() && fence.is_some_and(|f| stat.settled(&f));
        if meta.is_file() {
            let mut f = fsutil::open_nofollow(path, false, false)?;
            let before_ok = settled
                && fsutil::file_has_no_live_writer(&f, false)
                && f.metadata().ok().is_some_and(|m| {
                    let b = StatEntry::from_meta(&m, String::new());
                    b.matches(&stat) && fence.is_some_and(|fc| b.settled(&fc))
                });
            let hashed = if keep_bytes {
                let mut buf = Vec::with_capacity(meta.len().min(64 * 1024 * 1024) as usize);
                f.read_to_end(&mut buf)?;
                Some((git_hash_with(algo, GitObjKind::Blob, &buf), buf.len() as u64, Some(buf)))
            } else {
                hash_git_blob_open_with(algo, &mut f, meta.len())?.map(|(oid, len)| (oid, len, None))
            };
            if let Some((oid, len, bytes)) = hashed {
                cost::inc(Cost::FilesHashed);
                cost::add(Cost::BytesHashed, len);
                let after_ok = before_ok
                    && len == meta.len()
                    && f.metadata().ok().is_some_and(|m| StatEntry::from_meta(&m, String::new()).matches(&stat));
                return Ok((FlatFile::mode(meta), oid, bytes, after_ok.then(|| StatEntry { git_oid: oid.to_hex(), ..stat })));
            }
            // File grew/shrank between lstat and open: re-read through the pinned `O_NOFOLLOW` fd.
            let mut buf = Vec::new();
            use std::io::Seek;
            f.rewind()?;
            f.read_to_end(&mut buf)?;
            cost::inc(Cost::FilesHashed);
            cost::add(Cost::BytesHashed, buf.len() as u64);
            return Ok((FlatFile::mode(meta), git_hash_with(algo, GitObjKind::Blob, &buf), keep_bytes.then_some(buf), None));
        }
        let file = FlatFile::read(path, meta)?;
        cost::inc(Cost::FilesHashed);
        cost::add(Cost::BytesHashed, file.bytes.len() as u64);
        Ok((file.mode, git_hash_with(algo, GitObjKind::Blob, &file.bytes), keep_bytes.then_some(file.bytes), None))
    }

    /// Hash one workspace file, or take its hash from a settled cache entry.
    pub(crate) fn stat_hash_file_with(
        algo: GitHashAlgo,
        path: &Path,
        meta: &Metadata,
        rel: &str,
        stat_map: &HashMap<String, StatEntry>,
        fence: Option<StatFence>,
        keep_bytes: bool,
    ) -> Result<(u32, GitOid, Option<Vec<u8>>, Option<StatEntry>)> {
        if let Some((mode, oid)) = Self::stat_cache_hit(algo, meta, rel, stat_map, fence) {
            return Ok((mode, oid, None, None));
        }
        Self::hash_workspace_file_with(algo, path, meta, fence, keep_bytes)
    }

    #[cfg(test)]
    pub(crate) fn stat_hash_file(
        path: &Path,
        meta: &Metadata,
        rel: &str,
        stat_map: &HashMap<String, StatEntry>,
        fence: Option<StatFence>,
        keep_bytes: bool,
    ) -> Result<(u32, GitOid, Option<Vec<u8>>, Option<StatEntry>)> {
        Self::stat_hash_file_with(GitHashAlgo::Sha1, path, meta, rel, stat_map, fence, keep_bytes)
    }

    pub(crate) fn insert_stat_entries_tx(
        tx: &Connection,
        line_name: &str,
        entries: &[(String, StatEntry)],
        replace: bool,
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let verb = if replace { "INSERT OR REPLACE" } else { "INSERT OR IGNORE" };
        // Multi-row VALUES batches (500 rows × 10 per-row params + ?1 line_name = 5,001 params,
        // well under SQLite's 32,766 limit) keep bulk seeding / cold scans at O(1) SQL statements.
        for chunk in entries.chunks(500) {
            let mut sql = format!(
                "{verb} INTO stat_cache(line_name, path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid) VALUES "
            );
            for i in 0..chunk.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push_str("(?1,?,?,?,?,?,?,?,?,?,?)");
            }
            let mut stmt = tx.prepare(&sql)?;
            let mut values: Vec<Value> = Vec::with_capacity(1 + chunk.len() * 10);
            values.push(line_name.to_owned().into());
            // `?1` binds `line_name`; subsequent `?` placeholders auto-increment from 2..=1+10*N.
            for (p, e) in chunk {
                values.extend([
                    p.clone().into(),
                    e.dev.into(),
                    e.ino.into(),
                    e.size.into(),
                    e.mtime_sec.into(),
                    e.mtime_nsec.into(),
                    e.ctime_sec.into(),
                    e.ctime_nsec.into(),
                    (e.mode | STAT_MODE_LEASE_V1).into(),
                    e.git_oid.clone().into(),
                ]);
            }
            stmt.execute(params_from_iter(values))?;
        }
        Ok(())
    }

    pub(crate) fn apply_stat_cache_tx(
        tx: &Connection,
        line_name: &str,
        stale_paths: &[String],
        updates: &[(String, StatEntry)],
    ) -> Result<()> {
        if !stale_paths.is_empty() {
            let mut del = tx.prepare_cached("DELETE FROM stat_cache WHERE line_name = ?1 AND path = ?2")?;
            for p in stale_paths {
                del.execute(params![line_name, p])?;
            }
        }
        Self::insert_stat_entries_tx(tx, line_name, updates, true)
    }

    /// Run an optional stat-cache update inside a SQLite savepoint so a cache error warns without
    /// rolling back the enclosing authoritative transaction.
    pub(crate) fn best_effort_stat_cache_tx(tx: &Connection, line_name: &str, f: impl FnOnce(&Connection) -> Result<()>) {
        if tx.execute_batch("SAVEPOINT layr_stat_cache").is_err() {
            return;
        }
        match f(tx) {
            Ok(()) => {
                let _ = tx.execute_batch("RELEASE SAVEPOINT layr_stat_cache");
            }
            Err(e) => {
                let _ = tx.execute_batch("ROLLBACK TO SAVEPOINT layr_stat_cache; RELEASE SAVEPOINT layr_stat_cache");
                eprintln!("warning: cannot update the stat cache of line '{line_name}': {e:#}");
            }
        }
    }

    /// Store the stats a scan settled, drop stale rows, and optionally record write activity
    /// and cached `dirty_paths_json` in one write transaction. A stat-cache-only failure is warned
    /// and ignored; a lost activity record fails closed so an active line is never hidden.
    pub(crate) fn write_scan_state(
        &self,
        line: &LineRecord,
        write_stats: bool,
        stale_paths: &[String],
        updates: &[(String, StatEntry)],
        activity: Option<WriteActivity>,
        dirty_paths: Option<&[String]>,
    ) -> Result<()> {
        let do_stats = write_stats && (!stale_paths.is_empty() || !updates.is_empty());
        if !do_stats && activity.is_none() && dirty_paths.is_none() {
            return Ok(());
        }
        let authoritative = activity.is_some() || dirty_paths.is_some();
        let body = |tx: &Transaction<'_>| {
            if do_stats {
                Self::apply_stat_cache_tx(tx, &line.name, stale_paths, updates)?;
            }
            if let Some(dirty) = dirty_paths {
                tx.execute(
                    "UPDATE lines SET dirty_paths_json = ?1 WHERE name = ?2 AND layer_heads_json = ?3",
                    params![to_string(dirty)?, line.name, to_string(&line.layer_heads)?],
                )?;
            }
            activity.map_or(Ok(()), |at| Self::record_write_activity_tx(tx, line, at))
        };
        let written = if authoritative { self.db.write(body) } else { self.db.write_cache(body) };
        if authoritative {
            return written;
        }
        if let Err(e) = written {
            eprintln!(
                "warning: cannot update the stat cache of line '{}' ({} new entries, {} stale paths), so the next scan may hash these files again: {e:#}",
                line.name,
                updates.len(),
                stale_paths.len()
            );
        }
        Ok(())
    }

    /// A scan of a workspace whose `ctime` is not trusted (a FUSE mount, LayrFS or foreign) drops
    /// the line's rows: no stat key is kept for it, even one stored before the mount.
    pub(crate) fn drop_untrusted_stat_cache(&self, line_name: &str) {
        let any = self.db.read(|c| {
            Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM stat_cache WHERE line_name = ?1)", [line_name], |r| r.get::<_, bool>(0))?)
        });
        let dropped = match any {
            Ok(false) => return,
            Ok(true) => self.db.write(|tx| Self::clear_stat_cache_tx(tx, line_name)),
            Err(e) => Err(e),
        };
        if let Err(e) = dropped {
            eprintln!("warning: cannot drop the stat cache of line '{line_name}' on an untrusted filesystem: {e:#}");
        }
    }

    /// Drop every stat-cache row of `line_name`, so a new line with a reused name starts empty.
    pub(crate) fn clear_stat_cache_tx(tx: &Transaction<'_>, line_name: &str) -> Result<()> {
        tx.execute("DELETE FROM stat_cache WHERE line_name = ?1", params![line_name])?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(label: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("layr-stat-cache-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("ws/.git")).unwrap();
        d
    }

    #[test]
    fn gitfile_clock_requires_single_link() {
        let d = tmp("gitfile");
        let root = d.join("ws");
        let git = root.join(".git");
        fs::remove_dir(&git).unwrap();
        fs::write(&git, "gitdir: ../registration\n").unwrap();
        let dev = git.metadata().unwrap().dev() as i64;
        assert!(clock_marker(&root, dev, false).is_some());
        fs::hard_link(&git, d.join("alias")).unwrap();
        assert!(clock_marker(&root, dev, false).is_none());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn clock_marker_never_follows_or_blocks_on_a_planted_layr_clock() {
        let d = tmp("planted");
        let ws = d.join("ws");
        let Some(dev) = trusted_device(&ws) else { return };
        let clock = ws.join(".git/layr-clock");

        // A link to an outside file: the target's ctime does not move.
        let outside = d.join("outside.txt");
        fs::write(&outside, "x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let before = layr_objects::fsutil::FileStatKey::of(&fs::metadata(&outside).unwrap());
        std::os::unix::fs::symlink(&outside, &clock).unwrap();
        assert_eq!(clock_marker(&ws, dev, false), None);
        let after = layr_objects::fsutil::FileStatKey::of(&fs::metadata(&outside).unwrap());
        assert_eq!((before.ctime_secs, before.ctime_nanos), (after.ctime_secs, after.ctime_nanos));
        assert!(StatFence::read(&ws, false).is_some(), "a refused clock falls back to the coarse cutoff");

        // A dangling link: nothing is created at its target.
        fs::remove_file(&clock).unwrap();
        let missing = d.join("created-by-layr");
        std::os::unix::fs::symlink(&missing, &clock).unwrap();
        assert_eq!(clock_marker(&ws, dev, false), None);
        assert!(!missing.exists());

        // A FIFO: opened read-only without blocking, then refused as not a regular file.
        fs::remove_file(&clock).unwrap();
        let c = std::ffi::CString::new(clock.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(clock_marker(&ws, dev, false), None);

        // A linked `.git`: refused before anything is opened in it.
        fs::remove_file(&clock).unwrap();
        fs::remove_dir(ws.join(".git")).unwrap();
        fs::create_dir(d.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), ws.join(".git")).unwrap();
        assert_eq!(clock_marker(&ws, dev, false), None);
        assert!(!d.join("elsewhere/layr-clock").exists());

        // A real file works, and `advance` returns a later tick.
        fs::remove_file(ws.join(".git")).unwrap();
        fs::create_dir(ws.join(".git")).unwrap();
        let a = clock_marker(&ws, dev, false).unwrap();
        let b = clock_marker(&ws, dev, true).unwrap();
        assert!(b > a);

        // A read-only clock file still gives a reading: it is only ever opened for reading.
        fs::set_permissions(&clock, fs::Permissions::from_mode(0o444)).unwrap();
        let c = clock_marker(&ws, dev, false).unwrap();
        assert!(c > a);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn unsettled_stats_are_neither_used_nor_stored() {
        let d = tmp("unsettled");
        let ws = d.join("ws");
        let Some(dev) = trusted_device(&ws) else { return };
        let f = ws.join("a.txt");
        fs::write(&f, "AAAA\n").unwrap();
        let meta = fs::metadata(&f).unwrap();
        let stale = layr_objects::git_hash(GitObjKind::Blob, b"BBBB\n");
        let map: HashMap<_, _> = [("a.txt".to_owned(), StatEntry::from_meta(&meta, stale.to_hex()))].into();
        let real = layr_objects::git_hash(GitObjKind::Blob, b"AAAA\n");

        // A fence at or before the file's ctime: the matching entry is ignored and nothing is stored.
        let stat = StatEntry::from_meta(&meta, String::new());
        let early = StatFence { dev, before: (stat.ctime_sec, stat.ctime_nsec) };
        let (_, oid, _, update) = Repo::stat_hash_file(&f, &meta, "a.txt", &map, Some(early), false).unwrap();
        assert_eq!(oid, real);
        assert!(update.is_none());

        // A fence after it: the entry is used (here, deliberately stale, to prove the lookup).
        let late = StatFence { dev, before: (stat.ctime_sec + 1, 0) };
        let (_, oid, _, _) = Repo::stat_hash_file(&f, &meta, "a.txt", &map, Some(late), false).unwrap();
        assert_eq!(oid, stale);
        let (_, oid, _, update) = Repo::stat_hash_file(&f, &meta, "a.txt", &HashMap::new(), Some(late), false).unwrap();
        assert_eq!(oid, real);
        assert_eq!(update.map(|u| u.git_oid), Some(real.to_hex()));

        // Out-of-range nanoseconds are never settled.
        let bad = StatEntry { ctime_nsec: 1_000_000_000, ..stat };
        assert!(!bad.settled(&late));
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_mmap_writer_never_poisons_stat_cache_on_btrfs_or_ext4() {
        let d = tmp("live-mmap");
        let ws = d.join("ws");
        let Some(dev) = trusted_device(&ws) else { return };
        let f = ws.join("a.txt");
        fs::write(&f, "AAAA").unwrap();
        let rw = fs::OpenOptions::new().read(true).write(true).open(&f).unwrap();
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::unix::io::AsRawFd::as_raw_fd(&rw),
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        // Dirty page once, close writer fd while keeping mapping alive, then advance fence.
        unsafe { std::ptr::write_volatile(ptr as *mut u8, b'B') };
        drop(rw);
        let meta = fs::metadata(&f).unwrap();
        let stat = StatEntry::from_meta(&meta, String::new());
        let late = StatFence { dev, before: (stat.ctime_sec + 1, 0) };
        let (_, oid1, _, update1) = Repo::stat_hash_file(&f, &meta, "a.txt", &HashMap::new(), Some(late), false).unwrap();
        assert_eq!(oid1, layr_objects::git_hash(GitObjKind::Blob, b"BAAA"));
        assert!(update1.is_none(), "stat_cache must refuse to store a key while a writable MAP_SHARED mapping is open");

        // Second store into the already-dirty page does not fault; because nothing was cached, a later scan sees it.
        unsafe {
            std::ptr::write_volatile(ptr as *mut u8, b'C');
            libc::munmap(ptr, 4);
        }
        let meta2 = fs::metadata(&f).unwrap();
        let (_, oid2, _, update2) = Repo::stat_hash_file(&f, &meta2, "a.txt", &HashMap::new(), Some(late), false).unwrap();
        assert_eq!(oid2, layr_objects::git_hash(GitObjKind::Blob, b"CAAA"));
        assert!(update2.is_some(), "after writer unmaps, stat_cache may store the settled key");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn legacy_unversioned_stat_cache_rows_never_become_trusted_after_other_line_writes() {
        let d = tmp("legacy-stat-v1");
        let repo = Repo::init(&d, "demo").unwrap();
        let entry = StatEntry {
            dev: 1,
            ino: 2,
            size: 4,
            mtime_sec: 100,
            mtime_nsec: 0,
            ctime_sec: 100,
            ctime_nsec: 0,
            mode: 0o644,
            git_oid: "a".repeat(40),
        };
        // Simulate a legacy v2.25.0 row on line `other` (plain mode 0o644 without STAT_MODE_LEASE_V1).
        repo.db
            .write(|tx| {
                tx.execute(
                    "INSERT INTO stat_cache(line_name, path, dev, ino, size, mtime_sec, mtime_nsec, ctime_sec, ctime_nsec, mode, git_oid) \
                     VALUES ('other', 'a.txt', 1, 2, 4, 100, 0, 100, 0, ?1, ?2)",
                    params![0o644i64, entry.git_oid],
                )?;
                Ok(())
            })
            .unwrap();
        let fence = Some(StatFence { dev: 1, before: (200, 0) });
        // Writing a fresh lease-verified row on `main` must NOT resurrect `other`'s legacy row.
        repo.db.write(|tx| Repo::insert_stat_entries_tx(tx, "main", &[("m.txt".into(), entry.clone())], true)).unwrap();
        assert!(repo.load_stat_cache("main", fence).contains_key("m.txt"));
        assert!(repo.load_stat_cache("other", fence).is_empty(), "legacy row on other line must stay ignored");
        let sib = repo.db.read(|c| Repo::lookup_stat_entry_conn(c, "other", "a.txt")).unwrap();
        assert!(sib.is_none(), "sibling lookup must also reject legacy pre-lease rows");
        let _ = fs::remove_dir_all(&d);
    }
}
