//! Local line lifecycle (`line new/list/delete/attach/fork`) (ADR-0004).

use crate::db::ProjectDb;
use crate::layer::LayerRouter;
use crate::model::*;
use crate::repo::{NestedHazard, Repo, find_nested_git_or_project_db, resolve_path_with_symlinks, same_fs_dev, short_oid};
use anyhow::{Context, Result, anyhow, bail};
use layr_objects::{GitObjKind, GitOid};
use rusqlite::{OptionalExtension, params};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// A Git ref present in a line's `.git` mirror that is missing from or differs from Layr.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct NativeOnlyRef {
    pub line: String,
    pub archived: bool,
    pub name: String,
    pub oid: String,
    pub kind: String,
    pub peeled_oid: String,
    pub peeled_kind: String,
    pub reason: String,
}

/// Summary of importing native-only Git refs from one line into Layr.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct NativeRefImportReport {
    pub line: String,
    pub dry_run: bool,
    pub imported_refs: Vec<NativeOnlyRef>,
    pub imported_git_objects: usize,
    pub indexed_commits: usize,
    pub imported_tags: Vec<String>,
}

#[derive(Clone, Debug)]
struct ScannedNativeRef {
    git_dir: PathBuf,
    symref: Option<String>,
    info: NativeOnlyRef,
}

#[derive(Clone, Debug)]
struct RawGitRef {
    name: String,
    kind: String,
    oid: String,
    peeled_kind: String,
    peeled_oid: String,
    symref: Option<String>,
}

fn is_private_worktree_ref(name: &str) -> bool {
    ["refs/worktree/", "refs/bisect/", "refs/rewritten/"].iter().any(|p| name.starts_with(p))
}

pub fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':' | b'@')) {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Validate every entry in `objects/info/alternates` against the project's Layr object pool and
/// `git-packs` directory. When `allow_repair` is true, rebinds missing relocated Layr paths.
fn validate_or_repair_git_alternates(project_dir: &Path, pool_git_dir: &Path, allow_repair: bool) -> bool {
    let common = project_dir.join("common.git");
    let target = &common;
    if !target.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let alt = target.join("objects/info/alternates");
    if Repo::ensure_no_symlink_ancestors(target, "objects/info/alternates").is_err()
        || !alt.symlink_metadata().is_ok_and(|m| m.is_file())
    {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&alt) else { return false };
    let lines: Vec<&str> = raw.lines().filter(|s| !s.is_empty()).collect();
    if lines.is_empty() {
        return false;
    }
    let packs = project_dir.join("git-packs");
    let matches_path = |p: &Path, target: &Path| {
        p == target || (p.is_absolute() && p.canonicalize().ok().zip(target.canonicalize().ok()).is_some_and(|(a, b)| a == b))
    };
    let mut needs_rebind = false;
    let mut has_pool = false;
    let mut has_packs = false;
    for line in &lines {
        let p = Path::new(line);
        if !p.is_absolute() {
            return false;
        }
        if matches_path(p, pool_git_dir) {
            has_pool = true;
        } else if matches_path(p, &packs) {
            has_packs = true;
        } else if matches!(p.try_exists(), Ok(false)) && p.ends_with("objects/git") {
            has_pool = true;
            needs_rebind = true;
        } else if matches!(p.try_exists(), Ok(false)) && p.ends_with("git-packs") {
            needs_rebind = true;
        } else {
            return false;
        }
    }
    if !has_pool {
        return false;
    }
    if !allow_repair {
        return true;
    }
    if needs_rebind || (packs.is_dir() && !has_packs) {
        let mut body = format!("{}\n", pool_git_dir.display());
        if packs.is_dir() {
            body.push_str(&format!("{}\n", packs.display()));
        }
        return crate::git::write_alternates_atomic(&alt, &body).is_ok();
    }
    true
}

impl Repo {
    pub(crate) const LINE_COLS: &'static str =
        "name, path, mount_kind, layer_heads_json, active_epoch, attached_ref, change_id, dirty_paths_json, storage_id, is_attached, created_at, write_activity_at,
         write_activity_gen, pending_from_heads_json IS NOT NULL";

    pub(crate) fn line_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LineRecord> {
        Ok(LineRecord {
            name: r.get(0)?,
            path: r.get(1)?,
            mount_kind: r.get(2)?,
            layer_heads: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
            active_epoch: r.get::<_, i64>(4)?.max(0) as u64,
            attached_ref: r.get(5)?,
            change_id: r.get(6)?,
            dirty_paths: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
            unlanded_paths: Vec::new(),
            storage_id: r.get(8)?,
            is_attached: r.get::<_, i64>(9)? != 0,
            created_at: r.get(10)?,
            write_activity: WriteActivity::from_db(r.get(11)?),
            write_activity_gen: r.get(12)?,
            pending_workspace_op: r.get(13)?,
        })
    }

    /// The write activity of `dirty`, a native line's uncommitted paths against its heads: their
    /// newest write time (`0` for none), or untrusted.
    pub(crate) fn dirty_write_activity<'a>(root: &Path, dirty: impl IntoIterator<Item = &'a String>) -> WriteActivity {
        let mut probe = crate::repo_merge::WorkspaceProbe::default();
        for rel in dirty {
            // A symlinked parent would lead the stat out of the workspace, to an unrelated time.
            if Self::ensure_no_symlink_ancestors(root, rel).is_err() {
                probe.uncertain_dirty = true;
                continue;
            }
            let full = root.join(rel);
            match full.symlink_metadata() {
                Ok(m) => probe.note_meta(root, &m),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                    probe.note_closest_ancestor(root, &full)
                }
                Err(_) => probe.uncertain_dirty = true,
            }
        }
        if probe.uncertain_dirty { WriteActivity::Untrusted } else { WriteActivity::Recorded(probe.latest_dirty_mtime) }
    }

    /// Store a scan's `at` only if the line still has the generation, heads and record the scan
    /// started from, so a slow scan never replaces a newer record or hides a layr write that came
    /// after it, and no workspace operation is half done.
    pub fn record_write_activity_tx(tx: &rusqlite::Transaction<'_>, line: &LineRecord, at: WriteActivity) -> Result<()> {
        tx.execute("UPDATE lines SET write_activity_at = ?1, write_activity_gen = write_activity_gen + 1 WHERE name = ?2
                    AND write_activity_gen = ?3 AND layer_heads_json = ?4 AND write_activity_at IS ?5 AND pending_from_heads_json IS NULL",
            params![at.to_db(), line.name, line.write_activity_gen, serde_json::to_string(&line.layer_heads)?, line.write_activity.to_db()])?;
        Ok(())
    }

    /// Record that layr itself writes uncommitted files into native `line` (stash pop, rollback): call
    /// it before the first write and again after the last. An untrusted or unrecorded line stays so
    /// (only its own scan can trust its other files), and a newer record is kept. The generation
    /// always grows, so a scan that started before this call cannot record its result.
    pub fn note_workspace_write_tx(tx: &rusqlite::Transaction<'_>, line: &str) -> Result<()> {
        tx.execute(
            "UPDATE lines SET write_activity_at = CASE WHEN write_activity_at IS NULL OR write_activity_at < 0
                    THEN write_activity_at ELSE MAX(write_activity_at, ?1) END, write_activity_gen = write_activity_gen + 1
                    WHERE name = ?2 AND mount_kind = 'native'",
            params![now_unix(), line],
        )?;
        Ok(())
    }

    pub fn new_line_storage_id() -> String {
        format!("-{}", uuid::Uuid::now_v7().simple())
    }

    pub fn line_checkpoints_dir(&self, line_name: &str) -> PathBuf {
        let key =
            self.get_line(line_name).ok().flatten().map(|l| l.storage_key().to_string()).unwrap_or_else(|| line_name.to_string());
        self.project_dir.join("checkpoints").join(key)
    }

    pub(crate) fn is_managed_line_parts(&self, name: &str, raw_path: &str, storage_id: Option<&str>, is_attached: bool) -> bool {
        Self::is_managed_for(&self.home, name, raw_path, storage_id, is_attached)
    }

    fn is_managed_for(home: &Path, name: &str, raw_path: &str, storage_id: Option<&str>, is_attached: bool) -> bool {
        if is_attached {
            return false;
        }
        if storage_id.is_some() {
            return true;
        }
        let p = Path::new(raw_path);
        if !p.is_absolute() || !p.ends_with(Path::new("lines").join(name)) {
            return false;
        }
        let projs = home.join("projects");
        p.starts_with(&projs) || fs::canonicalize(&projs).ok().is_some_and(|cp| p.starts_with(cp))
    }

    /// Resolve a line's effective path and attached flag, rebinding managed lines to `<project_dir>/lines/<name>`
    /// after a home or project relocation. Shared by `Repo::resolve_line` and read-only CLI discovery.
    pub fn resolve_line_path_for(
        home: &Path,
        project_dir: &Path,
        name: &str,
        raw_path: &str,
        storage_id: Option<&str>,
        is_attached: bool,
    ) -> (String, bool) {
        if Self::is_managed_for(home, name, raw_path, storage_id, is_attached) {
            (project_dir.join("lines").join(name).to_string_lossy().to_string(), false)
        } else {
            (raw_path.to_string(), true)
        }
    }

    pub(crate) fn resolve_line(&self, mut l: LineRecord) -> LineRecord {
        (l.path, l.is_attached) =
            Self::resolve_line_path_for(&self.home, &self.project_dir, &l.name, &l.path, l.storage_id.as_deref(), l.is_attached);
        l
    }

    pub fn get_line(&self, name: &str) -> Result<Option<LineRecord>> {
        Ok(self
            .db
            .query_opt(&format!("SELECT {} FROM lines WHERE name = ?1", Self::LINE_COLS), params![name], Self::line_from_row)?
            .map(|l| self.resolve_line(l)))
    }

    pub fn list_lines(&self) -> Result<Vec<LineRecord>> {
        self.db.read(|conn| self.list_lines_conn(conn))
    }

    pub(crate) fn list_lines_conn(&self, conn: &rusqlite::Connection) -> Result<Vec<LineRecord>> {
        let mut stmt = conn
            .prepare(&format!("SELECT {} FROM lines ORDER BY CASE WHEN name='main' THEN 0 ELSE 1 END, name", Self::LINE_COLS))?;
        let rows = stmt.query_map([], Self::line_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|l| self.resolve_line(l)).collect())
    }

    pub fn line_new(&self, name: &str, rev: Option<&str>, attach_path: Option<&Path>) -> Result<LineRecord> {
        self.line_new_with_options(name, rev, attach_path, true)
    }

    /// Validate a workspace line name so it can never traverse outside `<project_dir>/lines/`.
    pub fn validate_line_name(name: &str) -> Result<()> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.starts_with(crate::WORK_SLOTS_DIR)
            || name.starts_with('-')
            || name.contains('/')
            || name.contains('\\')
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            bail!(
                "invalid line name '{name}': must be a single safe path segment without '/', '\\\\', leading '-', or control characters"
            );
        }
        Ok(())
    }

    fn check_ref_mutable_for_line(&self, name: &str, oid: Option<&str>) -> Result<()> {
        if let Some(oid) = oid
            && let Some(r) = self.get_ref(crate::layer::MAIN_LAYER, &format!("refs/heads/{name}"))?
            && r.immutable
            && r.target_oid != oid
        {
            bail!("ref 'refs/heads/{name}' in layer '{}' is immutable", crate::layer::MAIN_LAYER);
        }
        Ok(())
    }

    pub(crate) fn check_path_no_home_or_other_project_overlap(&self, canon: &Path) -> Result<()> {
        for forbidden in [
            fs::canonicalize(&self.home).unwrap_or_else(|_| self.home.clone()),
            fs::canonicalize(&self.project_dir).unwrap_or_else(|_| self.project_dir.clone()),
        ] {
            if canon.starts_with(&forbidden) || forbidden.starts_with(canon) {
                bail!("refusing to attach inside Layr storage directory '{}'", forbidden.display());
            }
        }
        let projects_root = self.home.join("projects");
        if projects_root.exists() {
            let rd = fs::read_dir(&projects_root).with_context(|| {
                format!("read projects directory '{}' to verify non-overlapping workspace path", projects_root.display())
            })?;
            for entry in rd {
                let entry = entry.with_context(|| {
                    format!("read entry in '{}' to verify non-overlapping workspace path", projects_root.display())
                })?;
                let proj = entry.file_name().to_string_lossy().to_string();
                if proj == self.project {
                    continue;
                }
                let proj_dir = entry.path();
                let canon_proj = fs::canonicalize(&proj_dir).unwrap_or_else(|_| proj_dir.clone());
                if canon.starts_with(&canon_proj) || canon_proj.starts_with(canon) {
                    bail!("refusing to attach inside Layr storage directory '{}'", canon_proj.display());
                }
                let db_path = proj_dir.join("meta.sqlite");
                match db_path.symlink_metadata() {
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => continue,
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("inspect project '{proj}' ({}) to verify non-overlapping workspace path", db_path.display())
                        });
                    }
                }
                let conn = ProjectDb::open_ro_wal_aware(&db_path).with_context(|| {
                    format!("cannot inspect project '{proj}' ({}) to verify non-overlapping workspace path", db_path.display())
                })?;
                let rows: Vec<(String, String, Option<String>, bool)> = conn
                    .prepare("SELECT name, path, storage_id, is_attached FROM lines")
                    .and_then(|mut s| {
                        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)))?.collect()
                    })
                    .or_else(|_| {
                        conn.prepare("SELECT name, path FROM lines")
                            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, None, false)))?.collect())
                    })
                    .with_context(|| format!("read lines from project '{proj}' to verify non-overlapping workspace path"))?;
                for (ex_name, ex_path, sid, is_att) in rows {
                    if Self::is_managed_for(&self.home, &ex_name, &ex_path, sid.as_deref(), is_att) {
                        continue;
                    }
                    let ex_c = fs::canonicalize(&ex_path).unwrap_or_else(|_| PathBuf::from(&ex_path));
                    if canon.starts_with(&ex_c) || ex_c.starts_with(canon) {
                        bail!("refusing to attach overlapping existing line '{ex_name}' at '{}'", ex_c.display());
                    }
                }
            }
        }
        Ok(())
    }

    fn resolve_and_check_attach_path(&self, attach_path: &Path) -> Result<PathBuf> {
        let abs_raw =
            if attach_path.is_absolute() { attach_path.to_path_buf() } else { std::env::current_dir()?.join(attach_path) };
        let abs_norm = resolve_path_with_symlinks(&abs_raw)?;
        let (mut cur, mut tail) = (abs_norm.as_path(), Vec::new());
        while cur.symlink_metadata().is_err() {
            let (Some(name), Some(par)) = (cur.file_name(), cur.parent()) else {
                break;
            };
            tail.push(name.to_os_string());
            cur = par;
        }
        if tail.is_empty() {
            let meta = cur.symlink_metadata()?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                bail!("refusing to attach onto non-directory '{}'", abs_norm.display());
            }
            if fs::read_dir(cur)?.next().is_some() {
                bail!(
                    "refusing to attach onto non-empty directory '{}'; --attach requires an empty or nonexistent directory (to import an existing Git checkout, use `layr new --from-git <dir>`)",
                    abs_norm.display()
                );
            }
        } else if !cur.is_dir() {
            bail!("refusing to attach under non-directory '{}'", cur.display());
        }
        let mut canon = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
        for seg in tail.into_iter().rev() {
            canon.push(seg);
        }
        let canon = resolve_path_with_symlinks(&canon)?;
        self.check_path_no_home_or_other_project_overlap(&canon)?;
        for ex in self.list_lines()? {
            let ex_c = fs::canonicalize(&ex.path).unwrap_or_else(|_| PathBuf::from(&ex.path));
            if canon.starts_with(&ex_c) || ex_c.starts_with(&canon) {
                bail!("refusing to attach overlapping existing line '{}' at '{}'", ex.name, ex_c.display());
            }
        }
        Ok(canon)
    }

    pub(crate) fn persist_line(&self, rec: &LineRecord, op: Option<(&str, &str)>) -> Result<()> {
        self.persist_line_with_seeds(rec, op, &[])
    }

    pub(crate) fn persist_line_with_seeds(
        &self,
        rec: &LineRecord,
        op: Option<(&str, &str)>,
        seeds: &[(String, crate::stat_cache::StatEntry)],
    ) -> Result<()> {
        let mut published = false;
        let insert = |tx: &rusqlite::Transaction<'_>| {
            Self::clear_stat_cache_tx(tx, &rec.name)?;
            self.insert_line_row(tx, rec, None)?;
            if !seeds.is_empty() {
                Self::best_effort_stat_cache_tx(tx, &rec.name, |c| Self::insert_stat_entries_tx(c, &rec.name, seeds, false));
            }
            if let Some(oid) = rec.layer_heads.get(crate::layer::MAIN_LAYER) {
                Self::upsert_ref_tx(
                    tx,
                    crate::layer::MAIN_LAYER,
                    &format!("refs/heads/{}", rec.name),
                    oid,
                    false,
                    rec.created_at,
                )?;
            }
            published = self.publish_new_branch(rec)?;
            Ok(())
        };
        let result = match op {
            Some((kind, summary)) => self.write_op(kind, summary, insert),
            None => self.db.write(insert),
        };
        if let Err(e) = result {
            if published {
                let branch = Self::line_attached_ref(rec);
                crate::git::update_refs(
                    &self.common_git(),
                    [(branch.as_str(), None, rec.layer_heads["main"].as_str())].into_iter(),
                )
                .with_context(|| format!("{e:#}; also failed to roll back {branch}"))?;
            }
            return Err(e);
        }
        self.finish_line_creation(rec);
        Ok(())
    }

    pub fn line_new_with_options(
        &self,
        name: &str,
        rev: Option<&str>,
        attach_path: Option<&Path>,
        include_private: bool,
    ) -> Result<LineRecord> {
        self.create_native_line(name, rev, attach_path, include_private, None, |_| Ok(())).map(|(line, _)| line)
    }

    pub fn line_fork(&self, src_name: &str, dst_name: &str) -> Result<LineRecord> {
        let src = self.get_line(src_name)?.ok_or_else(|| anyhow!("source line '{src_name}' not found"))?;
        self.create_native_line(dst_name, None, None, true, Some(&src), |_| Ok(())).map(|(line, _)| line)
    }

    pub fn initial_line_heads(&self, name: &str, rev: Option<&str>, include_private: bool) -> Result<BTreeMap<String, String>> {
        let main_oid = match rev {
            Some(r) => Some(
                self.resolve_single_rev(None, crate::layer::MAIN_LAYER, r)?
                    .ok_or_else(|| anyhow!("cannot resolve revision '{r}'"))?,
            ),
            None => self.get_ref(crate::layer::MAIN_LAYER, "refs/heads/main")?.map(|r| r.target_oid),
        };
        if self.get_line(crate::layer::MAIN_LAYER)?.is_some_and(|m| m.mount_kind == "lazy")
            || main_oid.as_ref().is_some_and(|o| GitOid::from_hex(o).ok().is_some_and(|go| !self.pool.has_git(&go)))
        {
            bail!("cannot create line '{name}' from lazy (unmaterialized) clone; run `layr pull` to hydrate first");
        }
        self.check_ref_mutable_for_line(name, main_oid.as_deref())?;
        self.resolve_initial_layer_heads(main_oid, include_private)
    }

    /// Serialize creation and source changes in the same order as multi-line operations.
    pub fn lock_line_creation(&self, name: &str, source: Option<&LineRecord>) -> Result<Vec<crate::repo::LineWorkspaceGuard>> {
        let mut names = vec![name];
        if let Some(src) = source {
            names.push(&src.name);
        }
        names.sort_unstable();
        names.dedup();
        let locks = names.into_iter().map(|n| self.lock_line_workspace(n)).collect::<Result<Vec<_>>>()?;
        if self.get_line(name)?.is_some() {
            bail!("line '{name}' already exists");
        }
        if self.get_archived_line(name)?.is_some() {
            bail!("line '{name}' is archived; restore it with `layr sys restore {name}`");
        }
        if let Some(src) = source {
            self.repair_pending_workspace_unlocked(&src.name)?;
            if !self.get_line(&src.name)?.is_some_and(|l| {
                l.storage_key() == src.storage_key()
                    && l.path == src.path
                    && l.mount_kind == src.mount_kind
                    && l.layer_heads == src.layer_heads
                    && l.active_epoch == src.active_epoch
            }) {
                bail!("input_changed: source line moved");
            }
        }
        Ok(locks)
    }

    fn directory_id(path: &Path) -> Option<(u64, u64, Option<std::time::SystemTime>)> {
        let m = path.symlink_metadata().ok()?;
        if !m.is_dir() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some((m.dev(), m.ino(), m.created().ok()))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Hold the reserved root open: its inode cannot be freed while the handle
    /// lives, so a replacement cannot reuse (dev, ino). Unlike APFS birth time,
    /// an older mtime cannot move it. A symlink or file is an occupied destination.
    #[cfg(unix)]
    fn pin_directory(path: &Path) -> Result<Option<(u64, u64, fs::File)>> {
        use std::os::unix::fs::MetadataExt;
        let dir = match layr_objects::fsutil::open_nofollow(path, false, true) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
                bail!("refusing to overwrite occupied destination '{}'", path.display())
            }
            r => r.with_context(|| format!("cannot open workspace '{}'", path.display()))?,
        };
        let m = dir.metadata()?;
        Ok(Some((m.dev(), m.ino(), dir)))
    }

    #[cfg(not(unix))]
    fn pin_directory(_: &Path) -> Result<Option<(u64, u64, fs::File)>> {
        Ok(None)
    }

    fn is_pinned(path: &Path, pin: &Option<(u64, u64, fs::File)>) -> bool {
        pin.as_ref().is_some_and(|(dev, ino, _)| Self::directory_id(path).is_some_and(|(d, i, _)| (d, i) == (*dev, *ino)))
    }

    /// Reserve a managed workspace under lock_line_creation. Keep interrupted
    /// copies intact, including any edits made after the creator was killed.
    pub fn create_line_dir(&self, name: &str) -> Result<PathBuf> {
        use std::io::Write;
        Self::validate_line_name(name)?;
        let dir = self.project_dir.join("lines");
        fs::create_dir_all(&dir)?;
        if !dir.symlink_metadata()?.is_dir() {
            bail!("untrusted lines directory '{}'", dir.display());
        }
        let path = dir.join(name);
        let marker = self.line_workspace_lock_path(name).with_extension("creating");
        let identity = || {
            let (dev, ino, born) = Self::directory_id(&path)?;
            serde_json::to_vec(&(dev, ino, born?)).ok()
        };
        if marker.try_exists()? {
            if !marker.symlink_metadata()?.is_file() {
                bail!("invalid creation marker");
            }
            if path.try_exists()? {
                if Some(fs::read(&marker)?) != identity() || self.get_line(name)?.is_some() {
                    bail!("refusing to overwrite occupied destination '{}'", path.display());
                }
                let saved = self.project_dir.join(format!("interrupted-{}", uuid::Uuid::now_v7()));
                fs::rename(&path, &saved)?;
                eprintln!("warning: preserved interrupted creation of '{name}' at {}", saved.display());
            }
            fs::remove_file(&marker)?;
        }
        fs::create_dir(&path).with_context(|| format!("cannot create line at occupied destination '{}'", path.display()))?;
        if let Some(id) = identity()
            && let Err(e) = fs::File::create_new(marker).and_then(|mut f| f.write_all(&id))
        {
            let _ = fs::remove_dir(&path);
            return Err(e.into());
        }
        Ok(path)
    }

    /// Keep the destination locked and unpublished until workspace preparation succeeds.
    pub fn create_native_line<T>(
        &self,
        name: &str,
        rev: Option<&str>,
        attach: Option<&Path>,
        include_private: bool,
        source: Option<&LineRecord>,
        prepare: impl FnOnce(&LineRecord) -> Result<T>,
    ) -> Result<(LineRecord, T)> {
        self.create_native_line_prepared(name, rev, attach, include_private, source, |rec, _| prepare(rec))
    }

    /// Like [`Self::create_native_line`], additionally accepting a map of `(before_key, after_key, mode)`
    /// for files whose mtime `prepare` lowered on a pinned fd so settled `stat_cache` seeds stay valid.
    pub fn create_native_line_prepared<T>(
        &self,
        name: &str,
        rev: Option<&str>,
        attach: Option<&Path>,
        include_private: bool,
        source: Option<&LineRecord>,
        prepare: impl FnOnce(
            &LineRecord,
            &mut std::collections::HashMap<String, (layr_objects::fsutil::FileStatKey, layr_objects::fsutil::FileStatKey, u32)>,
        ) -> Result<T>,
    ) -> Result<(LineRecord, T)> {
        Self::validate_line_name(name)?;
        let _attach_lock = attach.map(|_| self.lock_home_attach()).transpose()?;
        let _locks = self.lock_line_creation(name, source)?;
        let work = rev
            .and_then(|r| r.strip_prefix("run:"))
            .map(|id| {
                if source.is_some() || attach.is_some() || !include_private {
                    bail!("run inputs cannot be combined with --from-line, --attach or --no-private");
                }
                self.retained_work_input(id)
            })
            .transpose()?;
        let heads = if let Some(input) = &work {
            self.check_ref_mutable_for_line(name, Some(&input.layer_heads["main"]))?;
            input.layer_heads.clone()
        } else if let Some(src) = source {
            if src.mount_kind == "lazy" {
                bail!("cannot fork from lazy line '{}'; run layr pull first", src.name);
            }
            if src.mount_kind != "native" || attach.is_some() {
                bail!("native fork requires native lines");
            }
            self.check_ref_mutable_for_line(name, src.layer_heads.get("main").map(String::as_str))?;
            src.layer_heads.clone()
        } else {
            self.initial_line_heads(name, rev, include_private)?
        };
        let original = source.map(|src| self.fork_files(src, &[]).map(|files| (src, files))).transpose()?;
        let (path, existing) = if let Some(p) = attach {
            let path = self.resolve_and_check_attach_path(p)?;
            let existing = path.try_exists()?;
            if !existing {
                if let Some(p) = path.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::create_dir(&path)?;
            }
            (path, existing)
        } else {
            (self.create_line_dir(name)?, false)
        };
        let mut rec = LineRecord {
            name: name.into(),
            path: path.to_string_lossy().into_owned(),
            mount_kind: "native".into(),
            layer_heads: heads,
            active_epoch: source.map_or(0, |s| s.active_epoch),
            attached_ref: Some(format!("refs/heads/{name}")),
            change_id: new_change_id(),
            dirty_paths: Vec::new(),
            unlanded_paths: Vec::new(),
            storage_id: Some(Self::new_line_storage_id()),
            is_attached: attach.is_some(),
            created_at: now_unix(),
            // A new line from a commit is clean. A fork copies uncommitted files that no scan has
            // checked (`sys sweep` records it). A run input sets it from its scan below.
            write_activity: if source.is_none() && work.is_none() {
                WriteActivity::Recorded(0)
            } else {
                WriteActivity::Unrecorded
            },
            write_activity_gen: 0,
            pending_workspace_op: false,
        };
        let registration = self.registration_path(&rec)?;
        if registration.try_exists()? {
            bail!("Git worktree registration already exists");
        }
        let owned = Self::pin_directory(&path)?;
        if !path.symlink_metadata()?.is_dir() || fs::read_dir(&path)?.next().is_some() {
            bail!("refusing to overwrite occupied destination '{}'", path.display());
        }
        let result = (|| {
            let (kind, summary, original, raw_seeds, main_tree) = if let Some((src, files)) = original {
                let links = layr_objects::reflink::populate_workspace(
                    Path::new(&src.path),
                    &path,
                    &self.project_dir.join("caches"),
                    None,
                    true,
                )?;
                ("line_fork", format!("fork {} -> {name}", src.name), Some((src, files, links)), Vec::new(), None)
            } else {
                let (raw_seeds, main_tree) = self.populate_line(&rec, true)?;
                ("line_new", format!("create line {name}"), None, raw_seeds, main_tree)
            };
            let seed_map: std::collections::HashMap<String, crate::stat_cache::StatEntry> = raw_seeds.iter().cloned().collect();
            self.refresh_line_git_for_record_with_hints(&rec, (!seed_map.is_empty()).then_some(&seed_map), main_tree.as_ref())?;
            // Advance the fs clock before `prepare` so any edit made during `prepare` gets a
            // newer ctime and fails the post-prepare metadata check below.
            let pre_prepare_fence = (original.is_none() && work.is_none() && !raw_seeds.is_empty())
                .then(|| crate::stat_cache::StatFence::read(&path, true))
                .flatten();
            let restored = work.as_ref().map(|w| self.apply_work_entries(&rec, w)).transpose()?;
            let mut lowered = std::collections::HashMap::new();
            let prepared = prepare(&rec, &mut lowered)?;
            // External editors do not take our locks. Verify the copy before publishing it.
            let mut seeds = Vec::new();
            if let Some((src, mut before, links)) = original {
                if self.fork_files(src, &[])? != before {
                    bail!("input_changed: source changed while forking");
                }
                let mut isolated = Vec::new();
                for (path, target) in links {
                    let path = path.to_string_lossy().replace('\\', "/");
                    if let Some(link) = before.remove(&path)
                        && link != (0o120000, layr_objects::git_hash(GitObjKind::Blob, target.as_os_str().as_encoded_bytes()))
                    {
                        bail!("input_changed: managed link changed while forking");
                    }
                    isolated.push(path);
                }
                let (copied, found) = self.fork_files_with_seeds(&rec, &isolated, true)?;
                if copied != before {
                    bail!("input_changed: copied files or staged submodules differ from source");
                }
                seeds = found;
            } else if restored.is_none()
                && !existing
                && let Some(pre_fence) = pre_prepare_fence
            {
                let post_fence = (!lowered.is_empty()).then(|| crate::stat_cache::StatFence::read(&path, true)).flatten();
                seeds = raw_seeds
                    .into_iter()
                    .filter_map(|(rel, e)| {
                        if !e.settled(&pre_fence) {
                            return None;
                        }
                        let candidate = if let Some((before_k, after_k, mode)) = lowered.get(&rel) {
                            let pf = post_fence?;
                            let before_e = crate::stat_cache::StatEntry::from_key(before_k.clone(), *mode, String::new());
                            if !e.matches(&before_e) {
                                return None;
                            }
                            let updated = crate::stat_cache::StatEntry::from_key(after_k.clone(), *mode, e.git_oid.clone());
                            if !e.same_inode_identity(&updated) || !updated.settled(&pf) {
                                return None;
                            }
                            updated
                        } else {
                            e
                        };
                        fs::symlink_metadata(path.join(&rel))
                            .ok()
                            .filter(|m| {
                                m.is_file() && candidate.matches(&crate::stat_cache::StatEntry::from_meta(m, String::new()))
                            })
                            .map(|_| (rel, candidate))
                    })
                    .collect();
            }
            if let Some(entries) = restored {
                let scan = self
                    .work_files_match(&rec, &entries)?
                    .context("input_changed: workspace no longer matches the recorded input")?;
                rec.write_activity = Self::dirty_write_activity(Path::new(&rec.path), &scan.dirty);
            }
            if owned.is_some() && !Self::is_pinned(&path, &owned) {
                bail!("input_changed: workspace directory replaced");
            }
            self.persist_line_with_seeds(&rec, Some((kind, &summary)), &seeds)?;
            Ok((rec, prepared))
        })();
        if result.is_err() {
            let pinned = Self::is_pinned(&path, &owned);
            if pinned && existing && registration.canonicalize().is_ok_and(|p| crate::resolve_line_git_dir(&path).ok() == Some(p))
            {
                let _ = fs::remove_file(path.join(".git"));
            }
            let _ = fs::remove_dir_all(&registration);
            if pinned && !existing {
                let _ = fs::remove_dir_all(path);
            }
        }
        result
    }

    /// Identify our object pool by directory, including aliases such as
    /// /tmp and /private/tmp. Only repair a missing Layr pool after a move.
    pub(crate) fn sync_git_alternates_if_stale(&self) -> bool {
        validate_or_repair_git_alternates(&self.project_dir, &self.pool.git_objects_dir(), true)
    }

    pub(crate) fn check_no_staged_git_index_edits(
        &self,
        line: &LineRecord,
        head_oid: Option<&str>,
        require_synced: bool,
        allow_target: Option<&str>,
    ) -> Result<()> {
        self.check_no_staged_git_index_edits_with_tree(line, head_oid, require_synced, allow_target, None)
    }

    pub(crate) fn check_no_staged_git_index_edits_with_tree(
        &self,
        line: &LineRecord,
        head_oid: Option<&str>,
        require_synced: bool,
        allow_target: Option<&str>,
        known_head_tree: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
    ) -> Result<()> {
        // Undo of a closed line checks the destination before recreating it.
        if !Path::new(&line.path).try_exists()? && self.get_line(&line.name)?.is_none() {
            if self.get_archived_line(&line.name)?.is_some() {
                bail!("refused undo: archived line '{}' diverged", line.name);
            }
            return Ok(());
        }
        let dg = self.checked_git_dir(line, Path::new(&line.path))?;
        self.check_no_staged_git_index_edits_in(line, &dg, head_oid, require_synced, allow_target, known_head_tree)
    }

    fn check_no_staged_git_index_edits_in(
        &self,
        line: &LineRecord,
        dg: &Path,
        head_oid: Option<&str>,
        require_synced: bool,
        allow_target: Option<&str>,
        known_head_tree: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
    ) -> Result<()> {
        if !dg.is_dir() {
            return Ok(());
        }
        self.sync_git_alternates_if_stale();
        if !dg.join("HEAD").try_exists()? {
            if crate::git::read_synced_index_head_checked(dg)?.is_some() || dg.join("index").symlink_metadata().is_ok() {
                bail!("line '{}' is missing .git/HEAD while Git state exists; fix .git or pass --force", line.name);
            }
            return Ok(());
        }
        if !dg.join("index").symlink_metadata().is_ok() {
            return Ok(());
        }
        let compare_oid = if require_synced {
            let synced = crate::git::read_synced_index_head_checked(dg)?;
            let git_head = crate::git::resolve_git_head_checked(dg, Some(&self.pool), Some(&self.db))?;
            if allow_target.is_some() && git_head.as_deref() == allow_target {
                allow_target.map(str::to_string)
            } else if synced.as_deref() == head_oid || git_head.as_deref() == head_oid {
                head_oid.map(str::to_string)
            } else if synced.is_some() && synced == git_head {
                synced
            } else {
                return Ok(());
            }
        } else {
            head_oid.map(str::to_string)
        };
        let decoded = crate::git_index::read_git_index(dg);
        let matches_oid = |d: &crate::git_index::DecodedIndex, oid: &str| -> bool {
            if d.is_clean_verified(dg, oid) {
                return true;
            }
            let ok = if Some(oid) == head_oid
                && let Some(tree) = known_head_tree
            {
                crate::git_index::index_matches_tree(d, tree)
            } else {
                self.read_commit_git_entries(oid).is_ok_and(|t| crate::git_index::index_matches_tree(d, &t))
            };
            if ok {
                crate::git_index::note_verified_index(dg, d.index_sha1, oid);
            }
            ok
        };
        if let Some(head) = compare_oid.as_deref()
            && decoded.as_ref().is_some_and(|d| matches_oid(d, head))
        {
            return Ok(());
        }
        if let Some(target) = allow_target {
            if decoded.as_ref().is_some_and(|d| matches_oid(d, target)) {
                return Ok(());
            }
            if crate::git::clean_git_in(dg)
                .args(["diff-index", "--cached", "--quiet", target])
                .status()
                .is_ok_and(|s| s.code() == Some(0))
            {
                return Ok(());
            }
        }
        if let Some(head) = compare_oid.as_deref() {
            match crate::git::clean_git_in(dg).args(["diff-index", "--cached", "--quiet", head]).status() {
                Ok(s) if s.code() == Some(0) => {}
                Ok(s) if s.code() == Some(1) => {
                    bail!("line '{}' has staged native Git changes in .git/index; commit, unstage, or pass --force", line.name)
                }
                _ => bail!("cannot verify staged native Git index for line '{}'; fix .git/index or pass --force", line.name),
            }
        } else {
            if decoded.as_ref().is_some_and(|d| d.entries.is_empty()) {
                return Ok(());
            }
            match crate::git::clean_git_in(dg).args(["ls-files", "--cached"]).output() {
                Ok(o) if o.status.success() && o.stdout.is_empty() => {}
                Ok(o) if o.status.success() => {
                    bail!("line '{}' has staged native Git changes in .git/index; commit, unstage, or pass --force", line.name)
                }
                _ => bail!("cannot verify staged native Git index for line '{}'; fix .git/index or pass --force", line.name),
            }
        }
        Ok(())
    }

    pub(crate) fn read_synced_staged_gitlinks(
        &self,
        line: &LineRecord,
        head_oid: Option<&str>,
    ) -> Result<Option<BTreeMap<String, GitOid>>> {
        let dg = self.checked_git_dir(line, Path::new(&line.path))?;
        let idx_path = dg.join("index");
        if !dg.is_dir() || !idx_path.is_file() {
            return Ok(None);
        }
        let synced = match crate::git::read_synced_index_head_checked(&dg)? {
            Some(m) => Some(m.as_str()) == head_oid,
            None => crate::git::resolve_git_head_checked(&dg, Some(&self.pool), Some(&self.db))?.as_deref() == head_oid,
        };
        if !synced {
            return Ok(None);
        }
        // Index entries are authoritative even without .gitmodules. A nested
        // repository can be staged directly with git add or git update-index.
        if !dg.join("HEAD").is_file() {
            bail!("missing .git/HEAD in {} while .git/index exists; restore .git/HEAD or inspect .git", dg.display());
        }
        // Fast path: decode binary Git index directly (handles v2-v4 and split-index) without
        // spawning `git ls-files`, falling back to Git only for unsupported formats (e.g. sparse).
        let links = match crate::git_index::read_gitlinks(&dg)? {
            Some(links) => links,
            // A format the direct reader does not handle: Git reads it.
            None => {
                let out = crate::git::clean_git_cmd().arg("--git-dir").arg(&dg).args(["ls-files", "-s", "-z"]).output()?;
                if !out.status.success() {
                    bail!("cannot read Git index: {}", String::from_utf8_lossy(&out.stderr).trim());
                }
                String::from_utf8_lossy(&out.stdout)
                    .split('\0')
                    .filter_map(|row| row.strip_prefix("160000 "))
                    .filter_map(|l| {
                        let (meta, path) = l.split_once('\t')?;
                        let mut parts = meta.split_whitespace();
                        let oid = GitOid::from_hex(parts.next()?).ok()?;
                        Some((path.to_owned(), oid, parts.next().unwrap_or("0").parse().unwrap_or(u8::MAX)))
                    })
                    .collect()
            }
        };
        let mut map = BTreeMap::new();
        if links.is_empty() {
            return Ok(Some(map));
        }
        let router = LayerRouter::from_layers(&self.list_layers()?)?;
        for (path, o, stage) in links {
            let path = path.as_str();
            if stage != 0 {
                bail!("unmerged submodule gitlink '{path}' in .git/index (stage {stage}); resolve with git before snapping");
            }
            if router.layer_for_path(path) == crate::layer::MAIN_LAYER
                && router.layer_for_path(&format!("{path}/x")) == crate::layer::MAIN_LAYER
            {
                map.insert(path.to_string(), o);
            }
        }
        Ok(Some(map))
    }

    /// The caller holds the workspace lock. Once files have advanced, retries
    /// must only finish publishing the index and ref, preserving later edits.
    pub fn advance_clean_line_unlocked(
        &self,
        line: &LineRecord,
        old_heads: &BTreeMap<String, String>,
        materialize: bool,
    ) -> Result<()> {
        if materialize {
            self.sync_line_workspace_from_trees(line, old_heads)?;
        }
        let refresh = materialize && line.layer_heads.get("main") != old_heads.get("main");
        self.db.write(|tx| {
            let changed = tx.execute(
                "UPDATE lines SET layer_heads_json = ?1, dirty_paths_json = '[]',
                    mount_kind = CASE WHEN ?3 AND mount_kind = 'lazy' THEN 'native' ELSE mount_kind END,
                    pending_from_heads_json = ?4, pending_git_only = ?5, write_activity_gen = write_activity_gen + 1
                 WHERE name = ?2 AND pending_from_heads_json IS NULL",
                params![
                    serde_json::to_string(&line.layer_heads)?,
                    line.name,
                    materialize,
                    refresh.then(|| serde_json::to_string(old_heads)).transpose()?,
                    refresh
                ],
            )?;
            if changed != 1 {
                bail!("line '{}' changed while advancing", line.name);
            }
            Ok(())
        })?;
        if refresh {
            self.refresh_line_git_cas_unlocked(&line.name, Some(old_heads.get("main").map(String::as_str)))?;
            self.clear_workspace_sync_pending(&line.name, &line.layer_heads)?;
        }
        Ok(())
    }

    /// Linux mounts each line separately. An attached LayrFS line lives on
    /// a shared FSKit volume, so check the line-specific Git link instead.
    pub fn vfs_offline(&self, line: &LineRecord) -> bool {
        if line.mount_kind != "fuse" {
            return false;
        }
        let root = Path::new(&line.path);
        if !line.is_attached {
            return root.parent().is_none_or(|p| same_fs_dev(p, root));
        }
        let Ok(expected) = self.registration_path(line) else {
            return true;
        };
        // Layr writes the link from the uncanonicalized project dir (`/var/...` on macOS, any symlinked LAYR_HOME),
        // so compare the link's directory by identity. The name must be this line's mirror, and the mirror must not
        // be a symlink (refresh writes through it); a missing mirror still counts as online.
        let Ok(t) = fs::read_link(root.join(".git")).map(|t| root.join(t)) else {
            return true;
        };
        t.file_name() != expected.file_name()
            || expected.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink())
            || !t
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .zip(expected.parent().and_then(|p| p.canonicalize().ok()))
                .is_some_and(|(a, b)| a == b)
    }

    pub fn rev_line_name<'a>(line_context: Option<&'a str>, rev: &'a str) -> &'a str {
        let mut base = rev.trim();
        while let Some((b, _)) = crate::history::split_parent_suffix(base) {
            base = b.trim();
        }
        if matches!(base, "@" | "HEAD" | "head") {
            line_context.unwrap_or(crate::layer::MAIN_LAYER)
        } else {
            base.strip_prefix("refs/heads/").unwrap_or(base)
        }
    }

    /// If `rev` targets a line (including parent-suffix expressions like `@~1`, `feat ^`, or
    /// `refs/heads/<line>`), verify its native Git `HEAD` has not drifted from Layr's `main` head.
    pub fn check_rev_git_head_synced(&self, line_context: Option<&str>, rev: &str) -> Result<()> {
        let target = Self::rev_line_name(line_context, rev);
        if self.get_line(target)?.is_some() {
            let _ws_lock = self.lock_line_workspace(target)?;
            self.repair_pending_workspace_unlocked(target)?;
            if let Some(lr) = self.get_line(target)? {
                self.check_line_git_head_synced(&lr)?;
            }
        }
        Ok(())
    }

    /// Verify native Git `HEAD` in `line` has not drifted from Layr's recorded `main` head
    /// (for example via native `git commit`, `git merge`, `git reset`, or `git checkout`).
    pub fn check_line_git_head_synced(&self, line: &LineRecord) -> Result<()> {
        let dg = self.checked_git_dir(line, Path::new(&line.path))?;
        self.check_line_git_head_synced_in(line, &dg)
    }

    fn check_line_git_head_synced_in(&self, line: &LineRecord, dg: &Path) -> Result<()> {
        let layr_head = line.layer_heads.get(crate::layer::MAIN_LAYER).map(String::as_str);
        match fs::metadata(dg) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", dg.display())),
        }
        self.sync_git_alternates_if_stale();
        let synced_head = crate::git::read_synced_index_head_checked(dg)?;
        if !dg.join("HEAD").try_exists()? {
            if synced_head.is_some() || dg.join("index").symlink_metadata().is_ok() {
                bail!(
                    "line '{}' ({}) is missing .git/HEAD while Git state exists; restore .git/HEAD or inspect .git",
                    line.name,
                    line.path
                );
            }
            return Ok(());
        }
        let branch_ref = format!("refs/heads/{}", line.name);
        let raw_head = fs::read_to_string(dg.join("HEAD")).with_context(|| format!("read {}", dg.join("HEAD").display()))?;
        let trimmed = raw_head.trim();
        let expect_detached = layr_head.is_some() && crate::git::is_expected_detached_branch(dg, &branch_ref);
        let valid_head =
            if expect_detached { GitOid::from_hex(trimmed).is_ok() } else { trimmed == format!("ref: {branch_ref}") };
        if !valid_head {
            let (expected, fix) = if expect_detached {
                ("detached HEAD", "detach HEAD".into())
            } else {
                (branch_ref.as_str(), format!("run `git switch {}`", line.name))
            };
            bail!(
                "line '{}' ({}) has native Git HEAD '{trimmed}' instead of {expected}; inspect `git status` and {fix}",
                line.name,
                line.path
            );
        }
        self.check_branch_owner(&branch_ref, Some(dg))?;
        let git_head = crate::git::resolve_git_head_checked(dg, Some(&self.pool), Some(&self.db))?;
        if git_head.as_deref() == layr_head {
            if let Some(ref sh) = synced_head
                && Some(sh.as_str()) != layr_head
            {
                bail!(
                    "line '{}' ({}) has inconsistent {} ({}) for HEAD {}; inspect `git status` and run `layr snap -m ...` or realign the index",
                    line.name,
                    line.path,
                    crate::git::INDEX_SYNCED_MARKER,
                    short_oid(sh),
                    layr_head.map(short_oid).unwrap_or_else(|| "<unborn>".into()),
                );
            }
            return Ok(());
        }
        // A fresh lazy clone keeps `.git/HEAD` unborn until hydration, and a known Layr commit
        // matching `.git/layr-index-synced` is an unrefreshed offline mirror, not native drift.
        if line.mount_kind == "lazy" && git_head.is_none() && synced_head.is_none() {
            return Ok(());
        }
        let show = |o: Option<&str>| o.map_or_else(|| "<unborn>".into(), short_oid);
        let relation = match (git_head.as_deref(), layr_head) {
            (Some(g), Some(l))
                if crate::git::clean_git_in(dg)
                    .args(["merge-base", "--is-ancestor", l, g])
                    .output()
                    .is_ok_and(|o| o.status.success()) =>
            {
                "ahead of"
            }
            _ => "differs from",
        };
        let hint = if line.mount_kind == "lazy" {
            "save any native Git commits from that unhydrated lazy clone, then clear its HEAD and index (`git update-ref -d HEAD && git rm --cached -r --ignore-unmatch .`) before `layr pull`".into()
        } else {
            let reset = match layr_head {
                Some(h) => format!(", or `git reset --soft {}` to realign HEAD and keep files", short_oid(h)),
                None => ", or `git update-ref -d HEAD` to restore unborn HEAD and keep files".into(),
            };
            format!("save the native commit on another branch{reset}")
        };
        bail!(
            "line '{}' ({}) has native Git HEAD {} ({relation} Layr head {}); {hint}",
            line.name,
            line.path,
            show(git_head.as_deref()),
            show(layr_head)
        );
    }

    /// Check the shared Git worktree registration's index and HEAD when the workspace folder is gone.
    pub(crate) fn check_missing_line_git_clean(&self, line: &LineRecord) -> Result<()> {
        let dg = self.registration_path(line)?;
        self.check_no_staged_git_index_edits_in(
            line,
            &dg,
            line.layer_heads.get(crate::layer::MAIN_LAYER).map(String::as_str),
            false,
            None,
            None,
        )?;
        self.check_line_git_head_synced_in(line, &dg)
    }

    /// Verify native Git state (staged index, stash, native-only refs, drifted HEAD, and
    /// managed `.git` link integrity) for `line` without rescanning working-tree files.
    pub fn check_line_git_clean_unlocked(&self, line: &LineRecord) -> Result<()> {
        self.check_line_git_clean_with_tree(line, None)
    }

    fn check_line_git_clean_with_tree(
        &self,
        line: &LineRecord,
        main_tree: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
    ) -> Result<()> {
        let name = &line.name;
        let root_git = Path::new(&line.path).join(".git");
        if fs::symlink_metadata(&root_git).is_ok()
            && line.mount_kind == "fuse"
            && !self.vfs_offline(line)
            && !self.is_valid_line_git_dir(line)
        {
            bail!("line '{name}' has a modified .git link; restore it or pass --force");
        }
        self.check_no_staged_git_index_edits_with_tree(
            line,
            line.layer_heads.get(crate::layer::MAIN_LAYER).map(String::as_str),
            false,
            None,
            main_tree,
        )?;
        let native = self.scan_line_native_only_refs(line, false, false)?;
        let blocking: Vec<&ScannedNativeRef> = native.iter().filter(|r| is_private_worktree_ref(&r.info.name)).collect();
        if !blocking.is_empty() {
            let qname = shell_quote_arg(name);
            let shown: Vec<String> =
                blocking.iter().take(5).map(|r| format!("'{}' ({})", r.info.name, short_oid(&r.info.oid))).collect();
            let extra = if blocking.len() > 5 { format!(", ... (+{} more)", blocking.len() - 5) } else { String::new() };
            if blocking.len() == 1 {
                bail!(
                    "line '{name}' has native-only Git ref {}; run `layr git ref import --line {qname}` (or `layr git ref native`) or pass --force",
                    shown[0]
                );
            }
            bail!(
                "line '{name}' has {} native-only Git refs ({}{extra}); run `layr git ref import --line {qname}` (or `layr git ref native --line {qname}`) or pass --force",
                blocking.len(),
                shown.join(", ")
            );
        }
        self.check_line_git_head_synced(line).map_err(|e| anyhow!("{e}; or pass --force"))
    }

    /// Strictly read-only list of native-only Git refs across active and archived lines
    /// without creating locks, repairing alternates, or running schema migrations.
    pub fn list_native_only_refs_readonly(
        home: impl AsRef<Path>,
        project: &str,
        line_name: Option<&str>,
    ) -> Result<Vec<NativeOnlyRef>> {
        let home = Self::abs_home_path(home.as_ref())?;
        let (project_dir, mut probe) = Self::open_project_db_readonly(&home, project)?;
        let db = probe.transaction()?;
        let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > crate::db::CURRENT_SCHEMA_VERSION {
            bail!("newer schema version {version}, upgrade Layr first");
        }
        let pool = layr_objects::ObjectPool::open_readonly(home.join("objects"));
        Self::require_common_git_dir(&project_dir, project)?;
        let (active, archived) = Self::load_lines_for_native_scan(&home, &project_dir, &db)?;
        let mut out = Vec::new();
        let mut seen_shared = HashSet::new();
        let scan_set: Vec<(LineRecord, bool)> = match line_name {
            Some(target) => {
                if let Some(l) = active.into_iter().find(|l| l.name == target) {
                    vec![(l, false)]
                } else if let Some(l) = archived.into_iter().find(|l| l.name == target) {
                    vec![(l, true)]
                } else {
                    bail!("line '{target}' not found");
                }
            }
            None => active.into_iter().map(|l| (l, false)).chain(archived.into_iter().map(|l| (l, true))).collect(),
        };
        for (line, is_archived) in &scan_set {
            for item in Self::scan_line_native_only_refs_conn(&project_dir, &pool, &db, line, *is_archived, false)? {
                if line_name.is_none() && !is_private_worktree_ref(&item.info.name) && !seen_shared.insert(item.info.name.clone())
                {
                    continue;
                }
                out.push(item.info);
            }
        }
        out.sort_by(|a, b| a.archived.cmp(&b.archived).then_with(|| a.line.cmp(&b.line)).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Strictly read-only preview of `import_native_refs` without locks, DB writes, or alternates repair.
    pub fn preview_native_ref_import_readonly(
        home: impl AsRef<Path>,
        project: &str,
        line_name: &str,
        selected: &[String],
    ) -> Result<NativeRefImportReport> {
        let home = Self::abs_home_path(home.as_ref())?;
        let (project_dir, mut probe) = Self::open_project_db_readonly(&home, project)?;
        let db = probe.transaction()?;
        let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > crate::db::CURRENT_SCHEMA_VERSION {
            bail!("newer schema version {version}, upgrade Layr first");
        }
        let pool = layr_objects::ObjectPool::open_readonly(home.join("objects"));
        Self::require_common_git_dir(&project_dir, project)?;
        let (active, _) = Self::load_lines_for_native_scan(&home, &project_dir, &db)?;
        let active_names: HashSet<String> = active.iter().map(|l| l.name.clone()).collect();
        let line = active.into_iter().find(|l| l.name == line_name).ok_or_else(|| anyhow!("line '{line_name}' not found"))?;
        let native = Self::scan_line_native_only_refs_conn(&project_dir, &pool, &db, &line, false, false)?;
        let chosen = Self::select_and_validate_native_refs_conn(&db, line_name, &active_names, native, selected)?;
        let imported_tags =
            chosen.iter().filter(|r| r.info.name.starts_with("refs/tags/")).map(|r| r.info.name.clone()).collect();
        Ok(NativeRefImportReport {
            line: line_name.to_owned(),
            dry_run: true,
            imported_refs: chosen.into_iter().map(|r| r.info).collect(),
            imported_git_objects: 0,
            indexed_commits: 0,
            imported_tags,
        })
    }

    /// Read-only list of native-only Git refs in one line or across all active and archived lines.
    #[cfg(test)]
    pub fn list_native_only_refs(&self, line_name: Option<&str>) -> Result<Vec<NativeOnlyRef>> {
        Self::list_native_only_refs_readonly(&self.home, &self.project, line_name)
    }

    /// Import native-only Git refs (objects, commits with history, and annotated tag objects)
    /// from `line_name`'s `.git` directory into Layr's object pool and `refs` table.
    pub fn import_native_refs(
        &self,
        line_name: &str,
        selected: &[String],
        immutable: bool,
        dry_run: bool,
    ) -> Result<NativeRefImportReport> {
        if dry_run {
            return Self::preview_native_ref_import_readonly(&self.home, &self.project, line_name, selected);
        }
        let _ws_lock = self.lock_line_workspace(line_name)?;
        let line = self.require_line(line_name)?;
        let native = self.scan_line_native_only_refs(&line, false, true)?;
        let active_lines: HashSet<String> = self.list_lines()?.into_iter().map(|l| l.name).collect();
        let chosen =
            self.db.read(|conn| Self::select_and_validate_native_refs_conn(conn, line_name, &active_lines, native, selected))?;
        let imported_tags: Vec<String> =
            chosen.iter().filter(|r| r.info.name.starts_with("refs/tags/")).map(|r| r.info.name.clone()).collect();
        if chosen.is_empty() {
            return Ok(NativeRefImportReport {
                line: line_name.to_owned(),
                dry_run: false,
                imported_refs: Vec::new(),
                imported_git_objects: 0,
                indexed_commits: 0,
                imported_tags,
            });
        }

        let mut by_dir: BTreeMap<PathBuf, Vec<GitOid>> = BTreeMap::new();
        let mut commit_tips = Vec::new();
        let mut commit_seen = HashSet::new();
        for item in &chosen {
            let oid = GitOid::from_hex(&item.info.oid)?;
            by_dir.entry(item.git_dir.clone()).or_default().push(oid);
            if item.info.peeled_kind == "commit" {
                let peeled = GitOid::from_hex(&item.info.peeled_oid)?;
                if commit_seen.insert(peeled) {
                    commit_tips.push(peeled);
                }
            }
        }

        // Keep import pins alive until the SQLite refs transaction commits.
        let mut imports = Vec::with_capacity(by_dir.len());
        let mut clean_blobs = HashSet::new();
        let mut imported_git_objects = 0usize;
        for (dg, tips) in &by_dir {
            let imp = crate::git::import_git_dir_objects_multi(dg, &self.pool, tips)?;
            imported_git_objects += imp.imported.len();
            clean_blobs.extend(imp.clean_blobs.iter().copied());
            imports.push(imp);
        }
        let indexed_commits = if commit_tips.is_empty() {
            0
        } else {
            self.index_git_history_scanned(crate::layer::MAIN_LAYER, &commit_tips, true, &clean_blobs)?
        };

        // Revalidate Git dir (no repair) and raw refs (exact OID + non-symbolic) before committing.
        let valid_dir =
            Self::validated_line_git_dir_for_scan(&self.project_dir, &self.pool.git_objects_dir(), &line, false, false)?;
        for dg in by_dir.keys() {
            if dg != &valid_dir {
                bail!("Git directory '{}' for line '{line_name}' changed during import; retry", dg.display());
            }
            let raw_now: HashMap<String, (String, Option<String>)> =
                Self::read_raw_git_refs(dg, line_name)?.into_iter().map(|r| (r.name, (r.oid, r.symref))).collect();
            for item in chosen.iter().filter(|c| &c.git_dir == dg) {
                if raw_now.get(&item.info.name) != Some(&(item.info.oid.clone(), None)) {
                    bail!("native Git ref '{}' in line '{line_name}' changed during import; retry", item.info.name);
                }
            }
        }

        let now = now_unix();
        let summary = format!("import {} native ref(s) from line '{line_name}'", chosen.len());
        self.write_op("ref_import", &summary, |tx| {
            for item in &chosen {
                let rname = &item.info.name;
                if rname == crate::repo::MAIN_REF
                    || rname.strip_prefix("refs/heads/").is_some_and(|l| {
                        tx.query_row("SELECT EXISTS(SELECT 1 FROM lines WHERE name = ?1)", [l], |r| r.get::<_, i64>(0))
                            .unwrap_or(1) != 0
                    })
                {
                    bail!("cannot import active line branch '{rname}' from line '{line_name}'; run `layr snap -m ...` or move the native commit to another branch first");
                }
                let is_protected: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM protections WHERE ref_name = ?1)", [rname], |r| r.get(0),
                )?;
                if is_protected {
                    bail!("cannot import protected ref '{rname}' from line '{line_name}'");
                }
                let cur: Option<(String, i64)> = tx.query_row(
                    "SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2",
                    params![crate::layer::MAIN_LAYER, rname],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?;
                if let Some((old, imm)) = cur {
                    if old != item.info.oid {
                        bail!(
                            "ref '{rname}' already exists in Layr at {}{}; refusing to overwrite with {}",
                            short_oid(&old), if imm != 0 { " [immutable]" } else { "" }, short_oid(&item.info.oid),
                        );
                    }
                    if imm != 0 || !immutable { continue; }
                }
                Self::upsert_ref_tx(tx, crate::layer::MAIN_LAYER, rname, &item.info.oid, immutable, now)?;
            }
            Ok(())
        })?;
        drop(imports);
        drop(_ws_lock);
        let imported_names: Vec<&str> = chosen.iter().map(|r| r.info.name.as_str()).collect();
        self.mirror_moved_main_refs(&imported_names);
        Ok(NativeRefImportReport {
            line: line_name.to_owned(),
            dry_run: false,
            imported_refs: chosen.into_iter().map(|r| r.info).collect(),
            imported_git_objects,
            indexed_commits,
            imported_tags,
        })
    }

    fn load_lines_for_native_scan(
        home: &Path,
        project_dir: &Path,
        db: &rusqlite::Connection,
    ) -> Result<(Vec<LineRecord>, Vec<LineRecord>)> {
        let mut stmt = db.prepare(&format!("SELECT {} FROM lines ORDER BY name", Self::LINE_COLS))?;
        let mut active = stmt.query_map([], Self::line_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        for l in &mut active {
            (l.path, l.is_attached) =
                Self::resolve_line_path_for(home, project_dir, &l.name, &l.path, l.storage_id.as_deref(), l.is_attached);
        }
        let archived: Vec<LineRecord> = Self::read_archive(project_dir, db)?.into_iter().map(|a| a.record).collect();
        Ok((active, archived))
    }

    fn select_and_validate_native_refs_conn(
        conn: &rusqlite::Connection,
        line_name: &str,
        active_lines: &HashSet<String>,
        native: Vec<ScannedNativeRef>,
        selected: &[String],
    ) -> Result<Vec<ScannedNativeRef>> {
        let chosen: Vec<ScannedNativeRef> = if selected.is_empty() {
            native
        } else {
            let mut picked = Vec::new();
            let mut picked_names = HashSet::new();
            for req in selected {
                let matches: Vec<&ScannedNativeRef> = native
                    .iter()
                    .filter(|r| {
                        r.info.name == *req
                            || (!req.starts_with("refs/")
                                && (r.info.name == format!("refs/tags/{req}") || r.info.name == format!("refs/heads/{req}")))
                    })
                    .collect();
                match matches.as_slice() {
                    [] => bail!("native-only Git ref '{req}' not found in line '{line_name}'"),
                    [one] => {
                        if picked_names.insert(one.info.name.clone()) {
                            picked.push((*one).clone());
                        }
                    }
                    many => {
                        let names: Vec<&str> = many.iter().map(|r| r.info.name.as_str()).collect();
                        bail!(
                            "ref name '{req}' is ambiguous in line '{line_name}' (matches {}); pass the full refs/... name",
                            names.join(", ")
                        );
                    }
                }
            }
            picked
        };
        for item in &chosen {
            let rname = &item.info.name;
            crate::git::validate_strict_git_ref_name(rname)?;
            if let Some(ref sym) = item.symref {
                bail!("cannot import symbolic Git ref '{rname}' (points to '{sym}') in line '{line_name}'");
            }
            if rname == crate::repo::MAIN_REF || rname.strip_prefix("refs/heads/").is_some_and(|l| active_lines.contains(l)) {
                bail!(
                    "cannot import active line branch '{rname}' from line '{line_name}'; run `layr snap -m ...` or move the native commit to another branch first"
                );
            }
            let is_protected: bool =
                conn.query_row("SELECT EXISTS(SELECT 1 FROM protections WHERE ref_name = ?1)", [rname], |r| r.get(0))?;
            if is_protected {
                bail!("cannot import protected ref '{rname}' from line '{line_name}'");
            }
            let existing: Option<(String, i64)> = conn
                .query_row(
                    "SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2",
                    params![crate::layer::MAIN_LAYER, rname],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((old, imm)) = existing
                && old != item.info.oid
            {
                bail!(
                    "ref '{rname}' already exists in Layr at {}{}; refusing to overwrite with {}",
                    short_oid(&old),
                    if imm != 0 { " [immutable]" } else { "" },
                    short_oid(&item.info.oid),
                );
            }
        }
        Ok(chosen)
    }

    fn validated_line_git_dir_for_scan(
        project_dir: &Path,
        pool_git_dir: &Path,
        line: &LineRecord,
        archived: bool,
        allow_repair_alternates: bool,
    ) -> Result<PathBuf> {
        let name = &line.name;
        Self::validate_line_name(name)?;
        let common = project_dir.join("common.git");
        let id = Self::registration_id(line)?;
        let reg = common.join("worktrees").join(id);
        if !common.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !common.join("worktrees").symlink_metadata().is_ok_and(|m| m.is_dir())
            || !reg.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !validate_or_repair_git_alternates(project_dir, pool_git_dir, allow_repair_alternates)
        {
            bail!("line '{name}' does not have a valid shared Layr Git registration");
        }
        for f in ["locked", "commondir", "gitdir", "HEAD"] {
            if !reg.join(f).symlink_metadata().is_ok_and(|m| m.is_file()) {
                bail!("line '{name}' has invalid worktree metadata ({f})");
            }
        }
        if fs::read_to_string(reg.join("commondir"))?.trim() != "../.." {
            bail!("line '{name}' has invalid Git commondir");
        }
        if !archived {
            let root = Path::new(&line.path);
            if root.join(".git").symlink_metadata().is_ok()
                && (root.join(".git").symlink_metadata()?.is_symlink() != (line.mount_kind == "fuse")
                    || crate::resolve_line_git_dir(root)? != reg.canonicalize()?)
            {
                bail!("line '{name}' has a modified .git link");
            }
        }
        Ok(reg)
    }

    fn scan_line_native_only_refs(
        &self,
        line: &LineRecord,
        archived: bool,
        allow_repair_alternates: bool,
    ) -> Result<Vec<ScannedNativeRef>> {
        self.db.read(|conn| {
            Self::scan_line_native_only_refs_conn(&self.project_dir, &self.pool, conn, line, archived, allow_repair_alternates)
        })
    }

    fn read_raw_git_refs(dg: &Path, line_name: &str) -> Result<Vec<RawGitRef>> {
        let out_cmd = crate::git::clean_git_cmd()
            .current_dir(dg)
            .arg("--git-dir")
            .arg(dg)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args([
                "for-each-ref",
                "--format=%(refname)%09%(objecttype)%09%(objectname)%09%(*objecttype)%09%(*objectname)%09%(symref)",
                "refs/",
            ])
            .output()?;
        if !out_cmd.status.success() {
            bail!("failed to inspect native Git refs in line '{line_name}'");
        }
        let mut rows = Vec::new();
        for raw_row in out_cmd.stdout.split(|&b| b == b'\n') {
            let raw_row = raw_row.strip_suffix(b"\r").unwrap_or(raw_row);
            if raw_row.is_empty() {
                continue;
            }
            let cols: Vec<&[u8]> = raw_row.split(|&b| b == b'\t').collect();
            if cols.len() < 6 {
                bail!("malformed git for-each-ref output in line '{line_name}'");
            }
            let rname = std::str::from_utf8(cols[0]).map_err(|_| {
                anyhow!(
                    "line '{line_name}' contains non-UTF-8 Git ref name '{}'; rename or delete it with native git",
                    String::from_utf8_lossy(cols[0])
                )
            })?;
            let obj_type = std::str::from_utf8(cols[1]).with_context(|| format!("non-UTF-8 objecttype for ref '{rname}'"))?;
            let actual_oid = std::str::from_utf8(cols[2]).with_context(|| format!("non-UTF-8 objectname for ref '{rname}'"))?;
            let peeled_type_raw =
                std::str::from_utf8(cols[3]).with_context(|| format!("non-UTF-8 peeled type for ref '{rname}'"))?;
            let peeled_oid_raw =
                std::str::from_utf8(cols[4]).with_context(|| format!("non-UTF-8 peeled oid for ref '{rname}'"))?;
            let symref_raw = std::str::from_utf8(cols[5])
                .map_err(|_| anyhow!("line '{line_name}' symbolic ref '{rname}' has non-UTF-8 target"))?;
            rows.push(RawGitRef {
                name: rname.to_owned(),
                kind: obj_type.to_owned(),
                oid: actual_oid.to_owned(),
                peeled_kind: if peeled_type_raw.is_empty() { obj_type.to_owned() } else { peeled_type_raw.to_owned() },
                peeled_oid: if peeled_oid_raw.is_empty() { actual_oid.to_owned() } else { peeled_oid_raw.to_owned() },
                symref: (!symref_raw.is_empty()).then(|| symref_raw.to_owned()),
            });
        }
        Ok(rows)
    }

    fn scan_line_native_only_refs_conn(
        project_dir: &Path,
        pool: &layr_objects::ObjectPool,
        conn: &rusqlite::Connection,
        line: &LineRecord,
        archived: bool,
        allow_repair_alternates: bool,
    ) -> Result<Vec<ScannedNativeRef>> {
        let name = &line.name;
        let mut out = Vec::new();
        let dg =
            Self::validated_line_git_dir_for_scan(project_dir, &pool.git_objects_dir(), line, archived, allow_repair_alternates)?;
        let own_ref = Self::line_attached_ref(line);
        let mut commit_stmt = conn.prepare_cached("SELECT 1 FROM commits WHERE oid = ?1")?;
        let mut ref_stmt = conn.prepare_cached("SELECT target_oid, immutable FROM refs WHERE layer = ?1 AND name = ?2")?;
        for r in Self::read_raw_git_refs(&dg, name)? {
            if r.name.starts_with("refs/remotes/") {
                continue;
            }
            let actual_git = GitOid::from_hex(&r.oid)?;
            let peeled_git = GitOid::from_hex(&r.peeled_oid)?;
            let target_known = if r.peeled_kind == "commit" {
                commit_stmt.query_row([&r.peeled_oid], |_| Ok(())).optional()?.is_some() && pool.has_git(&actual_git)
            } else {
                pool.has_git(&actual_git) && pool.has_git(&peeled_git)
            };
            let existing: Option<(String, i64)> = ref_stmt
                .query_row(params![crate::layer::MAIN_LAYER, &r.name], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if target_known
                && existing.as_ref().is_some_and(|(o, _)| o != &r.oid)
                && r.name.starts_with("refs/heads/")
                && r.name != own_ref
                && r.oid == r.peeled_oid
                && r.peeled_kind == "commit"
                && Self::is_lagging_layr_branch_mirror(conn, project_dir, &r.name, &r.oid)?
            {
                continue;
            }
            let ref_mismatch = existing.as_ref().is_none_or(|(oid, _)| oid != &r.oid);
            if !target_known || ref_mismatch {
                let reason = if let Some((ref old, imm)) = existing
                    && old != &r.oid
                {
                    format!("Layr ref points to {}{}", short_oid(old), if imm != 0 { " [immutable]" } else { "" })
                } else if !target_known && r.peeled_kind == "commit" {
                    "target commit not in Layr".into()
                } else if r.kind == "tag" {
                    "annotated tag not recorded in Layr".into()
                } else {
                    "not recorded in Layr".into()
                };
                out.push(ScannedNativeRef {
                    git_dir: dg.clone(),
                    symref: r.symref,
                    info: NativeOnlyRef {
                        line: name.clone(),
                        archived,
                        name: r.name,
                        oid: r.oid,
                        kind: r.kind,
                        peeled_oid: r.peeled_oid,
                        peeled_kind: r.peeled_kind,
                        reason,
                    },
                });
            }
        }
        out.sort_by(|a, b| a.info.name.cmp(&b.info.name));
        Ok(out)
    }

    /// True only when Layr itself previously published `oid` on branch `name` (either `refs/heads/main`
    /// in `op_log` or the owning line's recorded writes), distinguishing lagging mirrors from manual Git moves.
    fn is_lagging_layr_branch_mirror(conn: &rusqlite::Connection, project_dir: &Path, name: &str, oid: &str) -> Result<bool> {
        if name == crate::repo::MAIN_REF {
            let mut stmt = conn.prepare_cached("SELECT before_json, after_json FROM op_log ORDER BY seq DESC")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                for raw in [row.get::<_, String>(0)?, row.get::<_, String>(1)?] {
                    if Self::parse_op_snapshot(&raw).ok().is_some_and(|(rs, _)| Self::main_ref_oid(&rs, name) == Some(oid)) {
                        return Ok(true);
                    }
                }
            }
            return Ok(false);
        }
        let mut stmt = conn.prepare_cached(&format!("SELECT {} FROM lines", Self::LINE_COLS))?;
        let active = stmt.query_map([], Self::line_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        let archived = Self::read_archive(project_dir, conn)?;
        active
            .iter()
            .chain(archived.iter().map(|a| &a.record))
            .find(|l| Self::line_attached_ref(l) == name)
            .map_or(Ok(false), |owner| Ok(Self::line_written_ref_oids_tx(conn, owner, name)?.contains(oid)))
    }

    pub fn check_line_clean_for_delete_unlocked(&self, name: &str) -> Result<()> {
        if name == crate::layer::MAIN_LAYER {
            bail!("cannot delete primary line 'main'");
        }
        self.repair_pending_workspace_unlocked(name)?;
        let line = self.require_line(name)?;
        let layers = self.effective_layers_for_line(Path::new(&line.path))?;
        let scan = self.scan_workspace(&line, &layers, None, None, false, false)?;
        if scan.changes.values().any(|v| !v.is_empty()) {
            bail!("line '{name}' has uncommitted changes; commit or pass --force");
        }
        let root = Path::new(&line.path);
        let gl_leaf = crate::repo_merge::GitTreeLeaf { mode: 0o160000, oid: GitOid::ZERO };
        for (gl, leaf) in scan.base.values().flat_map(|m| m.iter()) {
            if leaf.is_gitlink() && !Self::disk_matches_tree_leaf(&root.join(gl), &gl_leaf) {
                bail!("line '{name}' has local files in submodule '{gl}'; remove them or pass --force");
            }
        }
        if root.exists() {
            match find_nested_git_or_project_db(root) {
                NestedHazard::None => {}
                NestedHazard::GitRepo(nested) => {
                    bail!("line '{name}' contains nested git repository '{nested}'; remove it or pass --force");
                }
                NestedHazard::ProjectDb => {
                    bail!("line '{name}' contains a nested Layr project database; move it out or pass --force");
                }
                NestedHazard::Unreadable(dir) => {
                    bail!(
                        "cannot scan '{dir}' while checking line '{name}' for nested repos/databases; fix permissions or pass --force"
                    );
                }
            }
        }
        self.check_line_git_clean_with_tree(&line, scan.base.get(crate::layer::MAIN_LAYER))
    }

    /// Delete line `name`, retiring owned directories via O(1) rename into `<project_dir>/.layr-trash/`
    /// (falling back to synchronous removal only if atomic trash move is unavailable).
    pub fn line_delete(&self, name: &str, force: bool) -> Result<()> {
        let _lock = self.lock_line_workspace(name)?;
        if !force {
            self.check_line_clean_for_delete_unlocked(name)?;
        }
        self.delete_checked_line(name, force)
    }

    /// The caller has already checked the workspace or explicitly requested force.
    pub fn delete_checked_line(&self, name: &str, force: bool) -> Result<()> {
        if name == crate::layer::MAIN_LAYER {
            bail!("cannot delete primary line 'main'");
        }
        let line = self.require_line(name)?;
        if !force && !Path::new(&line.path).is_absolute() {
            bail!("line '{name}' has an ambiguous relative path '{}'; pass --force to remove metadata", line.path);
        }
        let managed_opt = self.validated_project_subdir("lines").map(|d| (d.clone(), d.join(name)));
        if let Some((ref lines_dir, ref managed)) = managed_opt {
            match managed.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) if force => {
                    bail!("line '{name}' mount point '{}' is unreadable ({e}); unmount it before deleting", managed.display())
                }
                Err(e) => bail!(
                    "line '{name}' mount point '{}' is unreadable ({e}); a dead LayrFS mount may remain, close it with `layr close --force {name}`",
                    managed.display()
                ),
                Ok(_) => {
                    let still_mounted = !same_fs_dev(lines_dir, managed)
                        || match layr_objects::mountinfo::read() {
                            Ok(rows) => rows.iter().any(|r| r.mount_point == *managed),
                            Err(e) => bail!("cannot read mount table before deleting line '{name}': {e}"),
                        };
                    if still_mounted {
                        bail!("line '{name}' is still mounted at '{}'; unmount it before deleting", managed.display());
                    }
                }
            }
        }
        let line_ref = format!("refs/heads/{name}");
        self.with_worktree_rollback(|changes| self.write_op("line_delete", &format!("delete line {name}"), |tx| {
            let explicit = line.attached_ref.as_deref() == Some(line_ref.as_str()) || line.attached_ref.is_none();
            tx.execute("DELETE FROM lines WHERE name = ?1", params![name])?;
            Self::clear_stat_cache_tx(tx, name)?;
            let oid: Option<String> = if explicit {
                tx.query_row(
                    "DELETE FROM refs WHERE layer = 'main' AND name = ?1 AND immutable = 0 AND NOT EXISTS (SELECT 1 FROM lines WHERE attached_ref = ?1) AND NOT EXISTS (SELECT 1 FROM archived_lines WHERE json_extract(row_json, '$.attached_ref') = ?1) RETURNING target_oid",
                    params![line_ref], |r| r.get(0),
                ).optional()?
            } else { None };
            tx.execute("DELETE FROM refs WHERE layer != 'main' AND name = ('refs/layers/' || layer || '/heads/' || ?1) AND immutable = 0", params![name])?;
            if explicit {
                if !force && oid.is_none() && line.layer_heads.contains_key("main") { bail!("cannot release owned branch {line_ref}"); }
                self.release_worktree(&line, oid.as_deref(), force)?;
                if !force { changes.push(crate::git_store::WorktreeUndo::Reattach(line.clone())); }
            }
            Ok(())
        }))?;
        let retire = |target: &Path, kind: &str| {
            let gone = crate::repo_gc::move_to_trash(&self.project_dir, target, kind)
                || crate::repo_gc::remove_dir_safe_preserving_dbs(target);
            if !gone {
                eprintln!("warning: closed line '{name}', but left {kind} '{}' in place", target.display());
            }
        };
        if !line.is_attached
            && let Some((lines_dir, managed)) = managed_opt
            && same_fs_dev(&lines_dir, &managed)
            && fs::symlink_metadata(&managed).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && let Ok(canon_managed) = fs::canonicalize(&managed)
            && fs::canonicalize(&line.path).ok().as_deref() == Some(canon_managed.as_path())
        {
            retire(&canon_managed, "line");
        }
        if (!line.is_attached || line.mount_kind == "fuse")
            && let Ok(dg) = self.registration_path(&line)
            && dg.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            retire(&dg, "git");
        }
        // `validate_line_name` forbids leading `-` while `new_line_storage_id()` always begins with `-`,
        // so `storage_key()` is disjoint between legacy (`storage_id = NULL`) and modern lines.
        let sid = line.storage_key();
        if line.storage_id.is_some() || Self::validate_line_name(sid).is_ok() {
            let mut owned_subdirs = vec![("checkpoints", sid.to_owned())];
            if line.mount_kind == "fuse" || cfg!(target_os = "macos") {
                owned_subdirs.push(("vfs-state", sid.to_owned()));
            }
            if line.mount_kind == "fuse" {
                owned_subdirs.push(("git", format!("{sid}.git")));
            }
            for (sub, entry) in owned_subdirs {
                if let Some(dir) = self.validated_project_subdir(sub) {
                    let target = dir.join(&entry);
                    if fs::symlink_metadata(&target).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                        && !crate::repo_gc::dir_contains_project_db(&target)
                    {
                        retire(&target, sub);
                    }
                }
            }
        }
        self.retire_line_cache(&line, retire);
        Ok(())
    }

    /// Retire a removed line's materialized native caches (`<project_dir>/caches/<name>`):
    /// modern isolated caches carry `.layr-owner == storage_id` and need only a fast declared-link
    /// check before O(1) rename; legacy unmarked caches keep the full deep symlink scan.
    pub(crate) fn retire_line_cache(&self, line: &LineRecord, retire: impl Fn(&Path, &str)) {
        let name = line.name.as_str();
        let mut name_components = Path::new(name).components();
        if name != "_unpacked"
            && !name.starts_with('.')
            && matches!(name_components.next(), Some(std::path::Component::Normal(_)))
            && name_components.next().is_none()
            && let Some(canon_caches) = self.validated_caches_root()
        {
            let cache_dir = canon_caches.join(name);
            if let Ok(meta) = fs::symlink_metadata(&cache_dir)
                && !meta.file_type().is_symlink()
                && meta.is_dir()
                && let Ok(canon_target) = fs::canonicalize(&cache_dir)
                && canon_target.parent() == Some(canon_caches.as_path())
                && !crate::repo_gc::dir_has_direct_project_db(&canon_target)
            {
                let owned_isolated = line.storage_id.as_deref().is_some_and(|sid| {
                    let marker = canon_target.join(".layr-owner");
                    let Ok(mm) = fs::symlink_metadata(&marker) else {
                        return false;
                    };
                    if mm.file_type().is_symlink() || !mm.is_file() {
                        return false;
                    }
                    #[cfg(unix)]
                    if std::os::unix::fs::MetadataExt::nlink(&mm) != 1 {
                        return false;
                    }
                    fs::read_to_string(&marker).ok().is_some_and(|s| s.trim() == sid)
                });
                if (owned_isolated || !crate::repo_gc::dir_contains_project_db(&canon_target))
                    && let Ok(referenced) = self.collect_referenced_cache_scopes(!owned_isolated, false)
                    && !referenced.contains(name)
                {
                    retire(&canon_target, "cache");
                }
            }
        }
    }

    /// Exclusively stamp a freshly created `<project_dir>/caches/<line>/.layr-owner` with this
    /// line's `storage_id` so isolated modern caches retire without scanning sibling workspaces
    /// for pre-2.6.3 undeclared links. Never overwrites an existing file or follows a symlink.
    pub fn mark_line_cache_owner(&self, line: &LineRecord) {
        let Some(ref sid) = line.storage_id else {
            return;
        };
        let Some(caches) = self.validated_caches_root() else {
            return;
        };
        let dir = caches.join(&line.name);
        if fs::symlink_metadata(&dir).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
            && !crate::repo_gc::dir_has_direct_project_db(&dir)
            && let Ok(mut f) = fs::OpenOptions::new().write(true).create_new(true).open(dir.join(".layr-owner"))
        {
            let _ = std::io::Write::write_all(&mut f, sid.as_bytes());
        }
    }
}

#[cfg(test)]
mod index_fast_path_tests {
    use super::*;

    fn build_v2_index(entries: &[(u32, &str)], exts: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for &(mode, path) in entries {
            let start = buf.len();
            buf.extend_from_slice(&[0u8; 24]);
            buf.extend_from_slice(&mode.to_be_bytes());
            buf.extend_from_slice(&[0u8; 32]);
            buf.extend_from_slice(&(path.len().min(0xfff) as u16).to_be_bytes());
            buf.extend_from_slice(path.as_bytes());
            let pad = ((buf.len() - start + 8) & !7) - (buf.len() - start);
            buf.extend(std::iter::repeat_n(0u8, pad));
        }
        for &(sig, payload) in exts {
            buf.extend_from_slice(sig);
            buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            buf.extend_from_slice(payload);
        }
        let sum = layr_objects::sha1_digest(&buf);
        buf.extend_from_slice(&sum);
        buf
    }

    #[test]
    fn rejects_gitlinks_sparse_dirs_and_lowercase_extensions() {
        let dg = std::env::temp_dir().join(format!("layr2-idx-test-{}-{}", std::process::id(), uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dg).unwrap();
        let idx = dg.join("index");
        let no_gitlinks = || {
            crate::git_index::read_git_index(&dg).is_some_and(|d| !d.entries.iter().any(|e| e.is_gitlink()) && !d.has_unmerged)
        };
        fs::write(&idx, build_v2_index(&[(0o100644, "a.txt")], &[(b"TREE", b"")])).unwrap();
        assert!(no_gitlinks());
        fs::write(&idx, build_v2_index(&[(0o160000, "sub")], &[])).unwrap();
        assert!(!no_gitlinks());
        fs::write(&idx, build_v2_index(&[(0o040000, "sparse/")], &[])).unwrap();
        assert!(!no_gitlinks());
        assert!(crate::git_index::read_gitlinks(&dg).unwrap().is_none());
        fs::write(&idx, build_v2_index(&[(0o100644, "a.txt")], &[(b"sdir", b"")])).unwrap();
        assert!(!no_gitlinks());
        assert!(crate::git_index::read_gitlinks(&dg).unwrap().is_none());
        let _ = fs::remove_dir_all(&dg);
    }
}
