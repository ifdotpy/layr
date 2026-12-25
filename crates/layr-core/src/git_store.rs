//! A project has either legacy standalone mirrors or one Git repository. The
//! workspace is never authoritative for the location of writable Git metadata.
use crate::{git, LineRecord, Repo};
use anyhow::{bail, Context, Result};
use layr_objects::GitOid;
use std::{collections::HashSet, fs, path::{Path, PathBuf}};

/// Read a gitfile relative to its containing directory, as Git does. Callers
/// that write to the result must additionally check the registered identity.
pub fn resolve_line_git_dir(root: &Path) -> Result<PathBuf> {
    let path = root.join(".git");
    let meta = path.symlink_metadata()?;
    if meta.is_dir() { return Ok(path); }
    let dir = if meta.is_symlink() {
        root.join(fs::read_link(&path)?)
    } else {
        if !meta.is_file() || meta.len() > 8192 { bail!("invalid gitfile {}", path.display()); }
        let raw = fs::read_to_string(&path)?;
        let value = raw.trim_end_matches(['\n','\r']).strip_prefix("gitdir: ")
            .filter(|s| !s.is_empty() && !s.contains(['\n','\r'])).context("invalid .git gitfile")?;
        root.join(value)
    };
    if !dir.is_dir() { bail!("invalid .git target {}", dir.display()); }
    Ok(dir.canonicalize()?)
}

fn plain_dir(path: &Path) -> Result<()> {
    if !path.symlink_metadata()?.is_dir() { bail!("not a plain Git directory: {}", path.display()); }
    Ok(())
}

fn write(path: &Path, data: &str) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, data.as_bytes(), "git", None, false)
}

impl Repo {
    pub fn common_git(&self) -> PathBuf { self.project_dir.join("common.git") }

    pub fn shared_git(&self) -> bool {
        !matches!(self.common_git().symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    }

    pub(crate) fn init_common_git(&self) -> Result<()> {
        let dir = self.common_git();
        fs::create_dir(&dir)?;
        for p in ["objects/info", "refs/heads", "refs/tags", "logs/refs", "worktrees", "info"] {
            fs::create_dir_all(dir.join(p))?;
        }
        fs::write(dir.join("HEAD"), "ref: refs/heads/main\n")?;
        fs::write(dir.join("config"), "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tcheckStat = minimal\n\tsplitIndex = true\n\tlogAllRefUpdates = true\n[extensions]\n\tworktreeConfig = true\n")?;
        fs::write(dir.join("config.worktree"), "[core]\n\tbare = true\n")?;
        git::write_alternates_atomic(&dir.join("objects/info/alternates"), &format!("{}\n", self.pool.git_objects_dir().display()))
    }

    pub fn line_git_dir(&self, line: &LineRecord) -> PathBuf {
        if self.shared_git() { self.common_git().join("worktrees").join(line.storage_key()) }
        else if line.mount_kind == "fuse" { self.project_dir.join("git").join(format!("{}.git", line.storage_key())) }
        else { Path::new(&line.path).join(".git") }
    }

    pub(crate) fn registration_path(&self, line: &LineRecord) -> Result<PathBuf> {
        if Self::line_attached_ref(line) != format!("refs/heads/{}", line.name) { bail!("unexpected attached branch for {}", line.name); }
        let id = line.storage_id.as_deref().context("missing Git worktree id")?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') { bail!("invalid Git worktree id"); }
        let common = self.common_git();
        plain_dir(&common)?;
        plain_dir(&common.join("worktrees"))?;
        Ok(common.join("worktrees").join(id))
    }

    pub(crate) fn checked_git_dir(&self, line: &LineRecord, root: &Path) -> Result<PathBuf> {
        if !self.shared_git() {
            let dg = root.join(".git");
            if dg.symlink_metadata().is_ok_and(|m| m.is_file()) { bail!("unsupported .git gitfile in {}", root.display()); }
            return Ok(dg);
        }
        let dir = self.registration_path(line)?;
        plain_dir(&dir)?;
        for file in ["locked", "commondir", "gitdir", "HEAD"] {
            if !dir.join(file).symlink_metadata()?.is_file() { bail!("invalid worktree {file}"); }
        }
        if fs::read_to_string(dir.join("commondir"))?.trim() != "../.." { bail!("invalid Git commondir"); }
        if line.mount_kind != "fuse" || !self.vfs_offline(line) || root.join(".git").symlink_metadata().is_ok() {
            if root.join(".git").symlink_metadata()?.is_symlink() != (line.mount_kind == "fuse")
                || resolve_line_git_dir(root)? != dir.canonicalize()? {
                bail!("line '{}' has a modified .git link", line.name);
            }
        }
        Ok(dir)
    }

    pub(crate) fn relink_worktree(&self, line: &LineRecord, root: &Path) -> Result<()> {
        if !self.shared_git() { return Ok(()); }
        let dir = self.checked_git_dir(line, root)?;
        let back = dir.join("gitdir");
        let value = format!("{}\n", root.join(".git").display());
        if fs::read_to_string(&back)? != value { write(&back, &value)?; }
        Ok(())
    }

    /// Check all registered HEADs, including user-created Git worktrees and
    /// offline mounts. Git update-ref alone ignores checkout ownership.
    pub(crate) fn check_branch_owner(&self, name: &str, owner: Option<&Path>) -> Result<()> {
        if !self.shared_git() || !name.starts_with("refs/heads/") { return Ok(()); }
        let common = self.common_git();
        plain_dir(&common)?;
        plain_dir(&common.join("worktrees"))?;
        for entry in fs::read_dir(common.join("worktrees"))? {
            let dir = entry?.path();
            if Some(dir.as_path()) == owner { continue; }
            plain_dir(&dir)?;
            let raw = fs::read_to_string(dir.join("HEAD"))?;
            if let Some(other) = raw.trim().strip_prefix("ref: ") && collides(name, other) {
                bail!("Git branch {name} conflicts with {other} checked out in {}", dir.display());
            }
        }
        Ok(())
    }

    fn register_worktree(&self, line: &LineRecord, dir: &Path) -> Result<()> {
        let root = Path::new(&line.path);
        let branch = Self::line_attached_ref(line);
        self.check_branch_owner(&branch, None)?;
        let common = self.common_git();
        let refs = Self::run_git_stdout("--git-dir", &common, &["for-each-ref", "--format=%(refname)", "refs/heads"])?;
        let mut detached = git::validate_strict_git_ref_name(&branch).is_err();
        for other in refs.lines().filter(|r| collides(&branch, r)) {
            if other.starts_with(&format!("{branch}/")) && self.get_ref("main", other)?.is_some() {
                detached = true;
            } else { bail!("Git branch {branch} conflicts with existing {other}"); }
        }
        let head = if detached {
            format!("{}\n", line.layer_heads.get("main").context("cannot detach an unborn line")?)
        } else { format!("ref: {branch}\n") };
        // Publish a complete, already locked registration. Never expose a
        // commondir outside worktrees to a workspace or to a Git writer.
        let tmp = common.join(format!("register-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&tmp)?;
        let result = (|| -> Result<()> {
            fs::write(tmp.join("locked"), "Managed by Layr\n")?;
            fs::write(tmp.join("commondir"), "../..\n")?;
            fs::write(tmp.join("gitdir"), format!("{}\n", root.join(".git").display()))?;
            fs::write(tmp.join("HEAD"), head)?;
            if detached { fs::write(tmp.join("layr-detached"), &branch)?; }
            let monitor = if line.mount_kind == "fuse" { "layr git fsmonitor" } else { "false" };
            fs::write(tmp.join("config.worktree"), format!("[core]\n\tfsmonitor = {monitor}\n"))?;
            fs::rename(&tmp, dir)?;
            Ok(())
        })();
        if result.is_err() { let _ = fs::remove_dir_all(tmp); }
        result?;
        if line.mount_kind != "fuse" {
            let target = if line.is_attached { dir.to_owned() }
                else { Path::new("../../common.git/worktrees").join(line.storage_key()) };
            use std::io::Write;
            writeln!(fs::File::create_new(root.join(".git"))?, "gitdir: {}", target.display())?;
        }
        Ok(())
    }

    pub(crate) fn sync_worktree(&self, line: &LineRecord, expected: Option<Option<&str>>, publish: bool) -> Result<()> {
        let dir = self.registration_path(line)?;
        let root = Path::new(&line.path);
        let fresh = !dir.try_exists()?;
        if !publish && !fresh { bail!("Git worktree registration already exists"); }
        if fresh { self.register_worktree(line, &dir)?; }
        else { self.relink_worktree(line, root)?; }
        let branch = Self::line_attached_ref(line);
        self.check_branch_owner(&branch, Some(&dir))?;
        if !self.sync_git_alternates_if_stale(&self.common_git()) { bail!("invalid Git alternates"); }
        let oid = line.layer_heads.get("main").map(|s| GitOid::from_hex(s)).transpose()?;
        let work = if fresh && line.mount_kind == "fuse" { &dir } else { root };
        let synced = git::read_synced_index_head_checked(&dir)?;
        let old = if fresh { Some(None) } else { Some(expected.unwrap_or(synced.as_deref())) };
        git::sync_index(work, &dir, &line.name, oid.as_ref(), old, Some(&self.common_git()), publish)?;
        self.sync_git_dir_remotes(&self.common_git());
        if work != dir { self.sync_git_dir_cache_excludes(root, &dir); }
        Ok(())
    }

    pub fn prepare_fuse_git(&self, line: &LineRecord) -> Result<PathBuf> {
        let dir = self.line_git_dir(line);
        if self.shared_git() {
            let path = self.registration_path(line)?;
            if path.try_exists()? { bail!("Git worktree registration already exists"); }
            if let Err(e) = self.sync_worktree(line, None, false) {
                if path.try_exists()? { fs::remove_dir_all(path)?; }
                return Err(e);
            }
        }
        else {
            fs::create_dir(&dir)?;
            self.sync_workspace_git(&dir, &dir, &line.name, line.layer_heads.get("main").map(String::as_str))?;
        }
        Ok(dir)
    }

    /// Publish only once preparation, copy verification and SQLite constraints
    /// have succeeded. A failed fork must never claim a branch on a retry.
    pub(crate) fn publish_new_branch(&self, line: &LineRecord) -> Result<()> {
        if !self.shared_git() { return Ok(()); }
        let dir = self.registration_path(line)?;
        let name = Self::line_attached_ref(line);
        self.check_branch_owner(&name, Some(&dir))?;
        let head = fs::read_to_string(dir.join("HEAD"))?;
        if git::is_expected_detached_branch(&dir, &name) {
            if Some(head.trim()) != line.layer_heads.get("main").map(String::as_str) { bail!("detached HEAD moved during fork"); }
        } else {
            if head.trim() != format!("ref: {name}") { bail!("Git HEAD moved during fork"); }
            if let Some(oid) = line.layer_heads.get("main") {
                git::update_refs(&self.common_git(), [(name.as_str(), Some(oid.as_str()), "")].into_iter())?;
            }
        }
        Ok(())
    }

    /// Closing an attached line or undoing creation leaves the directory
    /// behind. Keep its index and registration, but free the branch name.
    pub(crate) fn release_worktree(&self, line: &LineRecord, oid: Option<&str>, keep: bool) -> Result<()> {
        let dir = self.registration_path(line)?;
        let name = Self::line_attached_ref(line);
        if git::is_expected_detached_branch(&dir, &name) { return Ok(()); }
        self.check_branch_owner(&name, Some(&dir))?;
        if keep && fs::read_to_string(dir.join("HEAD"))?.trim() == format!("ref: {name}") {
            if let Some(old) = oid {
                return git::detach_and_delete(&self.common_git(), line.storage_key(), &name, old);
            }
            // There is no commit to detach to in an unborn checkout.
            if git::resolve_git_head_checked(&dir)?.is_some() { bail!("Git branch {name} has a native commit"); }
            let target = format!("refs/layr/unborn/{}", line.storage_key());
            let out = git::clean_git_in(&dir).args(["-c", "core.hooksPath=/dev/null", "symbolic-ref", "HEAD", &target]).output()?;
            if !out.status.success() { bail!("cannot release {name}: {}", String::from_utf8_lossy(&out.stderr)); }
        } else if let Some(old) = oid {
            git::update_refs(&self.common_git(), [(name.as_str(), None, old)].into_iter())?;
        }
        Ok(())
    }

    pub(crate) fn reattach_worktree(&self, line: &LineRecord) -> Result<()> {
        let dir = self.checked_git_dir(line, Path::new(&line.path))?;
        let name = Self::line_attached_ref(line);
        if git::is_expected_detached_branch(&dir, &name) { return Ok(()); }
        self.check_branch_owner(&name, Some(&dir))?;
        git::reattach_head(&dir, line.storage_key(), &name, line.layer_heads.get("main").map(String::as_str))
    }

    pub(crate) fn sync_common_refs(&self, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        let dg = self.common_git();
        plain_dir(&dg)?;
        let mut checked_out = Self::linked_worktree_heads(&dg)?;
        // A checkout switched by native Git still owns its original branch.
        if names.is_empty() || names.iter().any(|name| name.starts_with("refs/heads/")) {
            checked_out.extend(self.list_lines()?.iter().map(Self::line_attached_ref));
            checked_out.extend(self.db.query_vec("SELECT name FROM archived_lines", [], |row| {
                Ok(format!("refs/heads/{}", row.get::<_, String>(0)?))
            })?);
        }
        let allowed = |n: &str| Self::mirrorable_ref(n) && !checked_out.iter().any(|r| collides(n, r));
        let refs = if names.is_empty() { self.list_refs(Some("main"), None)? }
            else { names.iter().map(|n| self.get_ref("main", n)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect() };
        let refs: Vec<_> = refs.into_iter().filter(|r| allowed(&r.name)).collect();
        let prune: Vec<_> = removed.iter().filter(|(n,_)| allowed(n)).cloned().collect();
        self.mirror_git_refs(&dg, names, &refs, &prune, None, None)
    }
}

pub(crate) fn collides(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}
