//! Archived lines (`layr sys archive` / `layr sys restore`).
//!
//! An archived line leaves the `lines` table, so every command that walks lines (status overlap,
//! ref mirroring, fork, land, sync checks, listings) stops paying for it. Nothing is copied or
//! rewritten: the original `lines` row is kept verbatim in `archived_lines.row_json`, and the
//! workspace folder moves with one `rename(2)` from `<project>/lines/<name>` to
//! `<project>/archive/<storage_key>`. Uncommitted, untracked and ignored files, the line's `.git`
//! (index, reflog, local refs), permissions and mtimes all stay in place, so a restore returns the
//! same bytes. GC, cache retention and storage-key sweeps read `archived_lines` as roots.
//!
//! Order on disk: the DB transaction runs first, then the rename, both under the exclusive
//! archive-move lock (so a cache-scope scan never sees the line half moved) and the shared GC
//! snapshot barrier (so a GC mark never does). A crash between the two leaves
//! the row archived and the folder still under `lines/`; GC marks whichever location holds the
//! `.git` (and stays incomplete if neither does), and `line_restore` accepts either.

use crate::model::*;
use crate::repo::{Repo, same_fs_dev};
use anyhow::{Context, Result, anyhow, bail};
use layr_objects::fsutil::{lstat_opt, opt_io};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Project subdirectory that holds archived workspace folders.
pub const ARCHIVE_DIR: &str = "archive";

/// One archived line, as stored in `archived_lines`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ArchivedLine {
    pub name: String,
    /// The original `lines` row, with `path` resolved to the archived folder.
    pub record: LineRecord,
    /// `pending_from_heads_json` of the original row (a GC root while archived).
    pub pending_heads: Option<BTreeMap<String, String>>,
    /// Absolute path of the parked workspace folder.
    pub archive_dir: PathBuf,
    pub archived_at: i64,
    pub last_activity: i64,
    /// Changed paths (all layers) when the line was archived. They are kept in the folder.
    pub dirty_paths: usize,
}

/// A line that `archive_candidates` looked at.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ArchiveCandidate {
    pub name: String,
    pub last_activity: i64,
    pub dirty_paths: usize,
    /// `None` when the line can be archived; otherwise why it is kept.
    pub blocked: Option<String>,
}

fn value_to_json(v: rusqlite::types::ValueRef<'_>) -> Result<serde_json::Value> {
    use rusqlite::types::ValueRef;
    Ok(match v {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::Value::from(i),
        ValueRef::Real(f) => {
            serde_json::Number::from_f64(f).map(serde_json::Value::Number).context("non-finite REAL in lines row")?
        }
        ValueRef::Text(t) => serde_json::Value::String(std::str::from_utf8(t).context("non-UTF-8 TEXT in lines row")?.to_owned()),
        ValueRef::Blob(_) => bail!("BLOB column in lines row is not supported by archive"),
    })
}

fn json_to_value(v: &serde_json::Value) -> Result<rusqlite::types::Value> {
    use rusqlite::types::Value;
    Ok(match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::String(s) => Value::Text(s.clone()),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Integer(i),
            None => Value::Real(n.as_f64().context("bad number in archived row")?),
        },
        _ => bail!("unexpected JSON value in archived row"),
    })
}

type Row = serde_json::Map<String, serde_json::Value>;
/// The columns of [`Repo::ARCHIVED_COLS`].
type ArchivedRow = (String, String, String, i64, i64, i64);

/// A required TEXT column.
fn req_str(row: &Row, col: &str) -> Result<String> {
    row.get(col).and_then(|v| v.as_str()).map(str::to_owned).with_context(|| format!("column {col} is missing or not text"))
}

/// A nullable TEXT column: NULL or missing is `None`, any other type is an error.
fn opt_str(row: &Row, col: &str) -> Result<Option<String>> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => bail!("column {col} is not text"),
    }
}

fn req_int(row: &Row, col: &str) -> Result<i64> {
    row.get(col).and_then(|v| v.as_i64()).with_context(|| format!("column {col} is missing or not an integer"))
}

/// True when `s` is exactly one normal path component (no separator, `.`, `..` or root).
fn single_component(s: &str) -> bool {
    let mut c = Path::new(s).components();
    matches!(c.next(), Some(Component::Normal(n)) if n == std::ffi::OsStr::new(s)) && c.next().is_none()
}

/// Every mount point on this machine. Fails where the platform gives no mount table.
fn mount_points() -> Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        Ok(layr_objects::mountinfo::read().context("cannot read the mount table")?.into_iter().map(|r| r.mount_point).collect())
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CStr;
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: getfsstat fills at most `bufsize` bytes of plain statfs records.
        unsafe {
            let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
            if n < 0 {
                bail!("cannot read the mount table: {}", std::io::Error::last_os_error());
            }
            let mut buf: Vec<libc::statfs> = vec![std::mem::zeroed(); n as usize + 16];
            let bytes = (buf.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
            let n = libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT);
            if n < 0 {
                bail!("cannot read the mount table: {}", std::io::Error::last_os_error());
            }
            buf.truncate(n as usize);
            Ok(buf
                .iter()
                .map(|s| PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(s.f_mntonname.as_ptr()).to_bytes())))
                .collect())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        bail!("mount inspection is not available on this platform")
    }
}

/// Activity evidence of one line.
#[derive(Clone, Copy, Debug)]
pub struct LineActivity {
    /// Newest of creation, head commit times and write times of changed files (Unix seconds).
    pub at: i64,
    /// Changed paths, all layers.
    pub dirty: usize,
    /// Some write time could not be trusted; the line must count as active.
    pub uncertain: bool,
}

impl Repo {
    /// Every column of `lines` for `name`, by column name (unknown future columns included).
    fn raw_line_row_tx(tx: &rusqlite::Connection, name: &str) -> Result<Option<Row>> {
        let mut stmt = tx.prepare("SELECT * FROM lines WHERE name = ?1")?;
        let cols: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        let mut rows = stmt.query(params![name])?;
        let Some(r) = rows.next()? else { return Ok(None) };
        let mut map = Row::new();
        for (i, c) in cols.iter().enumerate() {
            map.insert(c.clone(), value_to_json(r.get_ref(i)?)?);
        }
        Ok(Some(map))
    }

    /// Decode an archived row. Fails closed on any missing or mistyped column, because GC roots
    /// come from it: empty heads would let GC sweep the line's commits.
    fn decode_archived(
        project_dir: &Path,
        (name, row_json, archive_rel, archived_at, last_activity, dirty_paths): ArchivedRow,
    ) -> Result<ArchivedLine> {
        (|| -> Result<ArchivedLine> {
            let row: Row = serde_json::from_str(&row_json).context("row_json is not a JSON object")?;
            Self::validate_line_name(&name)?;
            if req_str(&row, "name")? != name {
                bail!("row name does not match");
            }
            let layer_heads: BTreeMap<String, String> =
                serde_json::from_str(&req_str(&row, "layer_heads_json")?).context("layer_heads_json")?;
            let pending_heads: Option<BTreeMap<String, String>> = opt_str(&row, "pending_from_heads_json")?
                .map(|s| serde_json::from_str(&s).context("pending_from_heads_json"))
                .transpose()?;
            let dirty: Vec<String> = serde_json::from_str(&req_str(&row, "dirty_paths_json")?).context("dirty_paths_json")?;
            let storage_id = opt_str(&row, "storage_id")?;
            if storage_id.as_deref().is_some_and(|s| !single_component(s)) {
                bail!("storage_id is not one path component");
            }
            let rel = Path::new(&archive_rel);
            let mut comps = rel.components();
            let ok_rel = comps.next() == Some(Component::Normal(ARCHIVE_DIR.as_ref()))
                && matches!(comps.next(), Some(Component::Normal(_)))
                && comps.next().is_none();
            if !ok_rel {
                bail!("archive_dir '{archive_rel}' is not {ARCHIVE_DIR}/<one folder>");
            }
            let archive_dir = project_dir.join(rel);
            // The activity fields are internal and skipped by LineRecord's JSON decoder.
            let at = match row.get("write_activity_at") {
                Some(serde_json::Value::Null) => None,
                _ => Some(req_int(&row, "write_activity_at")?),
            };
            let record = LineRecord {
                name: name.clone(),
                path: archive_dir.to_string_lossy().into_owned(),
                layer_heads,
                mount_kind: req_str(&row, "mount_kind")?,
                change_id: req_str(&row, "change_id")?,
                created_at: req_int(&row, "created_at")?,
                active_epoch: req_int(&row, "active_epoch")?.max(0) as u64,
                attached_ref: opt_str(&row, "attached_ref")?,
                is_attached: false,
                storage_id,
                dirty_paths: dirty,
                unlanded_paths: Vec::new(),
                pending_workspace_op: pending_heads.is_some(),
                write_activity: WriteActivity::from_db(at),
                write_activity_gen: req_int(&row, "write_activity_gen")?,
            };
            Ok(ArchivedLine {
                name: name.clone(),
                record,
                pending_heads,
                archive_dir,
                archived_at,
                last_activity,
                dirty_paths: dirty_paths.max(0) as usize,
            })
        })()
        .with_context(|| format!("corrupt archived row for line '{name}'"))
    }

    const ARCHIVED_COLS: &'static str = "name, row_json, archive_dir, archived_at, last_activity, dirty_paths";

    /// All archived lines, sorted by name. Fails closed on a corrupt row.
    pub fn list_archived_lines(&self) -> Result<Vec<ArchivedLine>> {
        self.db.read(|conn| Self::read_archive(&self.project_dir, conn))
    }

    pub(crate) fn read_archive(project_dir: &Path, conn: &rusqlite::Connection) -> Result<Vec<ArchivedLine>> {
        let mut stmt = conn.prepare(&format!("SELECT {} FROM archived_lines ORDER BY name", Self::ARCHIVED_COLS))?;
        let rows: Vec<ArchivedRow> = stmt.query_map([], |r| r.try_into())?.collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(|row| Self::decode_archived(project_dir, row)).collect()
    }

    pub fn get_archived_line(&self, name: &str) -> Result<Option<ArchivedLine>> {
        let row = self.db.query_opt(
            &format!("SELECT {} FROM archived_lines WHERE name = ?1", Self::ARCHIVED_COLS),
            params![name],
            |r| r.try_into(),
        )?;
        row.map(|row| Self::decode_archived(&self.project_dir, row)).transpose()
    }

    /// Active lines plus archived lines. Use it where a line must keep its history, storage or
    /// ref ownership (GC roots, cache retention, amend safety); never in per-line hot loops.
    pub fn list_lines_with_archived(&self) -> Result<Vec<LineRecord>> {
        let (mut out, archived) = self.lines_and_archived()?;
        out.extend(archived.into_iter().map(|a| a.record));
        Ok(out)
    }

    /// Active and archived lines from one DB snapshot: a concurrent archive or restore moves a
    /// line between the two tables, and two separate reads could miss it in both.
    pub(crate) fn lines_and_archived(&self) -> Result<(Vec<LineRecord>, Vec<ArchivedLine>)> {
        self.db.read_snapshot(|conn| Ok((self.list_lines_conn(conn)?, Self::read_archive(&self.project_dir, conn)?)))
    }

    /// Folders that may hold an archived line's workspace: the archive folder, and the managed
    /// `lines/<name>` folder if a crash interrupted the move after the DB update.
    pub(crate) fn archived_workspace_candidates(&self, a: &ArchivedLine) -> Vec<PathBuf> {
        vec![a.archive_dir.clone(), self.project_dir.join("lines").join(&a.name)]
    }

    pub(crate) fn line_is_archived_tx(tx: &rusqlite::Connection, name: &str) -> Result<bool> {
        Ok(tx.query_row("SELECT 1 FROM archived_lines WHERE name = ?1", params![name], |_| Ok(())).optional()?.is_some())
    }

    /// True when an older macOS client left an FSKit view of this line (an upper folder under
    /// `vfs-state/` or an entry in `layrfs2-project.json`). Fails on an unreadable manifest.
    pub fn has_legacy_fskit_view(&self, line: &LineRecord) -> Result<bool> {
        if self.project_dir.join("vfs-state").join(line.storage_key()).try_exists()? {
            return Ok(true);
        }
        let path = self.project_dir.join("layrfs2-project.json");
        if !path.try_exists()? {
            return Ok(false);
        }
        let manifest: serde_json::Value = serde_json::from_slice(&fs::read(&path)?).context("invalid FSKit manifest")?;
        let lines = manifest["lines"].as_array().context("invalid FSKit manifest")?;
        Ok(lines.iter().any(|entry| entry["name"] == line.name))
    }

    /// Last activity of a line, with the status overlap rule: the newest of its creation time,
    /// its layer head commit times and the write times of its changed files (for a deleted file,
    /// its closest folder). It scans the workspace now rather than trust a recorded value.
    pub fn line_last_activity(&self, line: &LineRecord) -> Result<LineActivity> {
        let mut at = line.created_at;
        for oid in line.layer_heads.values() {
            at = at.max(self.get_commit(oid)?.with_context(|| format!("head commit {oid} is missing"))?.timestamp);
        }
        let root = Path::new(&line.path);
        let layers = self.effective_layers_for_line(root)?;
        let scan = self.scan_workspace(line, &layers, None, None, false, false)?;
        let dirty = scan.dirty.len();
        Ok(match Self::dirty_write_activity(root, &scan.dirty) {
            WriteActivity::Recorded(t) => LineActivity { at: at.max(t), dirty, uncertain: false },
            WriteActivity::Untrusted | WriteActivity::Unrecorded => LineActivity { at, dirty, uncertain: true },
        })
    }

    /// Checks that need only the row.
    fn archive_row_blocker(line: &LineRecord, current_line: Option<&str>) -> Result<()> {
        if line.name == crate::layer::MAIN_LAYER {
            bail!("'main' is never archived");
        }
        if current_line == Some(line.name.as_str()) {
            bail!("it is the current line");
        }
        if line.mount_kind != "native" {
            bail!("mount kind '{}' is not supported (native lines only)", line.mount_kind);
        }
        if line.is_attached {
            bail!("attached folder {} is not managed by Layr", line.path);
        }
        if line.storage_id.as_deref().is_some_and(|s| !single_component(s)) {
            bail!("storage id is not one path component");
        }
        Ok(())
    }

    /// The canonical managed folder of `name` (the `lines` folder must be a plain project folder).
    fn managed_line_dir(&self, name: &str) -> Result<PathBuf> {
        Ok(self.validated_project_subdir("lines").context("lines folder is not a plain project folder")?.join(name))
    }

    /// Live checks on the workspace: folder shape, pending update, legacy FSKit view, linked
    /// worktrees, mounts and processes (including this one). Fails closed on anything uncertain.
    fn archive_live_blocker(
        &self,
        line: &LineRecord,
        managed: &Path,
        held: Option<&[crate::proc_paths::HeldPath]>,
    ) -> Result<()> {
        let meta = fs::symlink_metadata(managed).with_context(|| format!("workspace {} is missing", managed.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!("workspace {} is not a plain folder", managed.display());
        }
        if self.read_pending_workspace_json(&line.name)?.is_some() {
            bail!("an interrupted workspace update is pending; run `layr status` in it first");
        }
        if self.has_legacy_fskit_view(line)? {
            bail!("it has a legacy FSKit view");
        }
        self.own_git_mirror_on_parent_fs(line, managed)?;
        if let Some(m) = mount_points()?.into_iter().find(|m| m.starts_with(managed)) {
            bail!("a file system is mounted at {}", m.display());
        }
        let cwd = std::env::current_dir().context("cannot read the current folder")?;
        if fs::canonicalize(&cwd).unwrap_or(cwd).starts_with(managed) {
            bail!("this command runs inside it");
        }
        let held = held.context("cannot list processes that use the workspace on this platform")?;
        if let Some(h) = crate::proc_paths::first_held_under(held, managed) {
            bail!("process {} uses it ({} {})", h.pid, h.kind, h.path.display());
        }
        Ok(())
    }

    /// Require this line's locked registration or its own standalone legacy
    /// mirror. An unrelated linked checkout must never be moved with the line.
    fn own_git_mirror_on_parent_fs(&self, line: &LineRecord, dir: &Path) -> Result<()> {
        let dg = self.checked_git_dir(line, dir)?;
        let gm = fs::symlink_metadata(&dg).with_context(|| format!("{} is missing", dg.display()))?;
        if gm.file_type().is_symlink() || !gm.is_dir() {
            bail!("{} is not a plain Layr Git mirror", dg.display());
        }
        let head = dg.join("HEAD");
        if !fs::symlink_metadata(&head).is_ok_and(|m| m.is_file()) {
            bail!("{} is not a plain file", head.display());
        }
        let root = dir.canonicalize()?;
        let entries = fs::read_dir(self.common_git().join("worktrees"))?;
        crate::git_store::visit_worktrees(entries, Some(&dg), |other| {
            let back = other.join("gitdir");
            if !back.symlink_metadata()?.is_file() {
                bail!("invalid linked worktree {}", back.display());
            }
            let location = other.join(fs::read_to_string(back)?.trim());
            // An offline checkout can lack even the parent of .git. Resolve its nearest existing ancestor.
            let mut inside = location.starts_with(dir) || location.starts_with(&root);
            if !inside {
                for path in location.ancestors() {
                    match path.canonicalize() {
                        Ok(p) => {
                            inside = p.starts_with(&root);
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            if inside {
                bail!("it has linked Git worktrees in {}", other.display());
            }
            Ok(())
        })?;
        let linked = dg.join("worktrees");
        if opt_io(fs::read_dir(&linked)).context("cannot read .git/worktrees")?.is_some_and(|mut rd| rd.next().is_some()) {
            bail!("it has linked Git worktrees in {}", linked.display());
        }
        let parent = dir.parent().context("bad workspace path")?;
        if !same_fs_dev(parent, dir) {
            bail!("workspace {} is a mount point", dir.display());
        }
        Ok(())
    }

    /// List lines inactive for at least `inactive_secs`, each with the reason it is blocked (if
    /// any). Archive them with `line_archive(.., Some(cutoff))` so later activity is noticed.
    pub fn archive_candidates(&self, inactive_secs: i64, current_line: Option<&str>) -> Result<(i64, Vec<ArchiveCandidate>)> {
        let cutoff = now_unix() - inactive_secs;
        let held = crate::proc_paths::held_paths();
        let mut out = Vec::new();
        for line in self.list_lines()? {
            if line.name == crate::layer::MAIN_LAYER || line.mount_kind != "native" || line.is_attached {
                continue;
            }
            let (last_activity, dirty_paths, mut blocked) = match self.line_last_activity(&line) {
                Ok(a) if a.uncertain => (a.at, a.dirty, Some("write times cannot be trusted".to_owned())),
                Ok(a) => (a.at, a.dirty, None),
                Err(e) => (line.created_at, 0, Some(format!("cannot read workspace: {e:#}"))),
            };
            if blocked.is_none() && last_activity > cutoff {
                continue;
            }
            if blocked.is_none()
                && let Err(e) = Self::archive_row_blocker(&line, current_line)
                    .and_then(|()| self.managed_line_dir(&line.name))
                    .and_then(|m| self.archive_live_blocker(&line, &m, held.as_deref()))
            {
                blocked = Some(format!("{e:#}"));
            }
            out.push(ArchiveCandidate { name: line.name, last_activity, dirty_paths, blocked });
        }
        Ok((cutoff, out))
    }

    /// Archive line `name`. The workspace folder (with every uncommitted, untracked and ignored
    /// file) moves under `<project>/archive/` and the line leaves the active `lines` table.
    /// With `max_activity`, refuse a line whose activity is newer than that time.
    pub fn line_archive(&self, name: &str, current_line: Option<&str>, max_activity: Option<i64>) -> Result<ArchivedLine> {
        Self::validate_line_name(name)?;
        let _ws = self.lock_line_workspace(name)?;
        self.line_archive_locked(name, current_line, max_activity).map_err(|e| anyhow!("cannot archive line '{name}': {e:#}"))
    }

    fn line_archive_locked(&self, name: &str, current_line: Option<&str>, max_activity: Option<i64>) -> Result<ArchivedLine> {
        let line = match self.get_line(name)? {
            Some(l) => l,
            None if self.get_archived_line(name)?.is_some() => bail!("it is already archived"),
            None => bail!("line not found"),
        };
        Self::archive_row_blocker(&line, current_line)?;
        let managed = self.managed_line_dir(name)?;
        // The slow activity walk runs first; the live checks (processes, mounts) run right before the move.
        let activity = self.line_last_activity(&line)?;
        // Only the inactivity policy depends on age. An explicit archive by name moves whatever
        // the line holds, so untrusted write times do not block it.
        if let Some(cut) = max_activity {
            if activity.uncertain {
                bail!("write times of its changed files cannot be trusted");
            }
            if activity.at > cut {
                bail!("it became active after the plan was made");
            }
        }
        self.archive_live_blocker(&line, &managed, crate::proc_paths::held_paths().as_deref())?;
        fs::create_dir_all(self.project_dir.join(ARCHIVE_DIR))?;
        let archive_root = self.validated_project_subdir(ARCHIVE_DIR).context("archive folder is not a plain project folder")?;
        let leaf = match &line.storage_id {
            Some(sid) => sid.clone(),
            None => format!("{name}{}", Self::new_line_storage_id()),
        };
        let archive_rel = Path::new(ARCHIVE_DIR).join(&leaf);
        let target = archive_root.join(&leaf);
        if fs::symlink_metadata(&target).is_ok() {
            bail!("{} already exists", target.display());
        }
        let archived_at = now_unix();
        // GC marks under the exclusive barrier: it sees the line either active in lines/ or archived in archive/.
        let moves = self.lock_archive_moves()?;
        let barrier = self.pool.lock_gc_shared()?;
        self.db.write(|tx| {
            let row = Self::raw_line_row_tx(tx, name)?.context("line vanished")?;
            let heads: BTreeMap<String, String> = serde_json::from_str(&req_str(&row, "layer_heads_json")?)?;
            if heads != line.layer_heads || req_int(&row, "write_activity_gen")? != line.write_activity_gen { bail!("input_changed: line moved"); }
            if opt_str(&row, "pending_from_heads_json")?.is_some() { bail!("input_changed: a workspace update is pending"); }
            if req_str(&row, "mount_kind")? != "native" || req_int(&row, "is_attached")? != 0 { bail!("input_changed: line is no longer a managed native line"); }
            tx.execute(
                "INSERT INTO archived_lines(name, row_json, archive_dir, archived_at, last_activity, dirty_paths) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![name, serde_json::to_string(&row)?, archive_rel.to_string_lossy(), archived_at, activity.at, activity.dirty as i64],
            )?;
            tx.execute("DELETE FROM lines WHERE name = ?1", params![name])?;
            Ok(())
        })?;
        if let Err(e) = fs::rename(&managed, &target) {
            // Put the row back: the folder never moved.
            let undo = self.db.write(|tx| Self::reinsert_archived_row_tx(tx, name, None));
            let e = anyhow!(e).context(format!("move {} to {}", managed.display(), target.display()));
            return Err(match undo {
                Ok(()) => e,
                Err(u) => e.context(format!("also failed to restore the line row: {u:#}")),
            });
        }
        if let Err(e) = self.relink_worktree(&line, &target) {
            fs::rename(&target, &managed).with_context(|| format!("{e:#}; also failed to move {} back", target.display()))?;
            self.db
                .write(|tx| Self::reinsert_archived_row_tx(tx, name, None))
                .with_context(|| format!("{e:#}; also failed to restore line {name}"))?;
            self.relink_worktree(&line, &managed).with_context(|| format!("{e:#}; also failed to restore Git link"))?;
            return Err(e);
        }
        drop(barrier);
        drop(moves);
        self.get_archived_line(name)?.context("archived row vanished")
    }

    /// Move the archived row back to `lines`. `path` replaces the stored path (restore writes the
    /// current managed path, so a moved `LAYR_HOME` does not turn the line into an attached one).
    fn reinsert_archived_row_tx(tx: &rusqlite::Connection, name: &str, path: Option<&str>) -> Result<()> {
        let row_json: String = tx
            .query_row("SELECT row_json FROM archived_lines WHERE name = ?1", params![name], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("line '{name}' is not archived"))?;
        let mut row: Row = serde_json::from_str(&row_json)?;
        if req_str(&row, "name")? != name {
            bail!("archived row of '{name}' names another line");
        }
        if let Some(p) = path {
            // Files may have changed while parked. Invalidate pre-archive scans as well.
            let next = req_int(&row, "write_activity_gen")?.checked_add(1).context("write activity generation overflow")?;
            row.insert("write_activity_at".into(), serde_json::Value::Null);
            row.insert("write_activity_gen".into(), next.into());
            row.insert("path".into(), p.into());
            row.insert("is_attached".into(), 0.into());
        }
        let live_cols: std::collections::HashSet<String> = tx
            .prepare("SELECT name FROM pragma_table_info('lines')")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        if let Some(c) = row.keys().find(|c| !live_cols.contains(*c)) {
            bail!("archived row has column '{c}' that table lines no longer has");
        }
        let cols: Vec<&String> = row.keys().collect();
        let sql = format!(
            "INSERT INTO lines({}) VALUES({})",
            cols.iter().map(|c| format!("\"{c}\"")).collect::<Vec<_>>().join(", "),
            (1..=cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", "),
        );
        let vals = cols.iter().map(|c| json_to_value(&row[c.as_str()])).collect::<Result<Vec<_>>>()?;
        tx.execute(&sql, rusqlite::params_from_iter(vals))?;
        tx.execute("DELETE FROM archived_lines WHERE name = ?1", params![name])?;
        Ok(())
    }

    /// Restore an archived line: move its folder back to `<project>/lines/<name>`, put the
    /// original row back and bring its Git alternates, remotes and mirror refs up to date.
    pub fn line_restore(&self, name: &str) -> Result<LineRecord> {
        Self::validate_line_name(name)?;
        let _ws = self.lock_line_workspace(name)?;
        let a = self.get_archived_line(name)?.ok_or_else(|| match self.get_line(name) {
            Ok(Some(_)) => anyhow!("line '{name}' is not archived"),
            _ => anyhow!("archived line '{name}' not found"),
        })?;
        if self.get_line(name)?.is_some() {
            bail!("an active line '{name}' already exists");
        }
        fs::create_dir_all(self.project_dir.join("lines"))?;
        let managed = self.managed_line_dir(name)?;
        let leaf = a.archive_dir.file_name().context("bad archive folder")?;
        // Anything at either location that is not a plain folder is an error, never "absent":
        // the crash branch below would otherwise adopt a stray folder as the line.
        let src = match self.validated_project_subdir(ARCHIVE_DIR) {
            Some(root) => Some(root.join(leaf)),
            None if matches!(lstat_opt(&self.project_dir.join(ARCHIVE_DIR)), Ok(None)) => None,
            None => bail!("{} is not a plain project folder", self.project_dir.join(ARCHIVE_DIR).display()),
        };
        let plain_dir = |p: &Path| -> Result<bool> {
            match lstat_opt(p).with_context(|| format!("cannot read {}", p.display()))? {
                Some(m) if !m.is_dir() => bail!("{} is not a plain folder", p.display()),
                found => Ok(found.is_some()),
            }
        };
        let in_archive = src.as_deref().map(plain_dir).transpose()?.unwrap_or(false);
        let in_lines = plain_dir(&managed)?;
        let stored_path = self.project_dir.join("lines").join(name).to_string_lossy().into_owned();
        let moves = self.lock_archive_moves()?;
        let barrier = self.pool.lock_gc_shared()?;
        let moved = match (src, in_archive, in_lines) {
            (Some(src), true, false) => {
                self.own_git_mirror_on_parent_fs(&a.record, &src)
                    .with_context(|| format!("{} is not the archived workspace", src.display()))?;
                fs::rename(&src, &managed).with_context(|| format!("move {} back to {}", src.display(), managed.display()))?;
                Some(src)
            }
            // A crash after the DB update left the folder in place.
            (_, false, true) => {
                self.own_git_mirror_on_parent_fs(&a.record, &managed)
                    .with_context(|| format!("{} is not the archived workspace", managed.display()))?;
                None
            }
            (_, true, true) => bail!("both {} and {} exist; move one away first", a.archive_dir.display(), managed.display()),
            _ => bail!("workspace of archived line '{name}' is missing ({})", a.archive_dir.display()),
        };
        if let Err(e) = self
            .relink_worktree(&a.record, &managed)
            .and_then(|_| self.db.write(|tx| Self::reinsert_archived_row_tx(tx, name, Some(&stored_path))))
        {
            if let Some(src) = moved
                && let Err(m) =
                    fs::rename(&managed, &src).map_err(anyhow::Error::from).and_then(|_| self.relink_worktree(&a.record, &src))
            {
                return Err(e.context(format!("also failed to move {} back to {}: {m}", managed.display(), src.display())));
            }
            return Err(e);
        }
        drop(barrier);
        drop(moves);
        let line = self.get_line(name)?.context("restored row vanished")?;
        if !self.sync_git_alternates_if_stale() {
            eprintln!("warning: restored line '{name}', but its Git alternates could not be refreshed");
        }
        self.sync_line_cache_excludes(&line);
        Ok(line)
    }
}
