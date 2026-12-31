//! Each project uses one shared bare Git repository (`common.git`) with linked worktrees.
//! The workspace is never authoritative for the location of writable Git metadata.
use crate::{LineRecord, Repo, git};
use anyhow::{Context, Result, bail};
use layr_objects::{GitHashAlgo, GitOid};
use rusqlite::OptionalExtension;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Read a gitfile relative to its containing directory, as Git does. Callers
/// that write to the result must additionally check the registered identity.
pub fn resolve_line_git_dir(root: &Path) -> Result<PathBuf> {
    let path = root.join(".git");
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        return Ok(path.canonicalize()?);
    }
    let dir = if meta.is_symlink() {
        root.join(fs::read_link(&path)?)
    } else {
        if !meta.is_file() || meta.len() > 8192 {
            bail!("invalid gitfile {}", path.display());
        }
        use std::io::Read;
        let file = layr_objects::fsutil::open_nofollow(&path, false, false)?;
        if !file.metadata()?.is_file() {
            bail!("invalid gitfile {}", path.display());
        }
        let mut raw = String::new();
        file.take(8193).read_to_string(&mut raw)?;
        if raw.len() > 8192 {
            bail!("oversized gitfile {}", path.display());
        }
        let value = raw
            .trim_end_matches(['\n', '\r'])
            .strip_prefix("gitdir: ")
            .filter(|s| !s.is_empty() && !s.contains(['\n', '\r']))
            .context("invalid .git gitfile")?;
        root.join(value)
    };
    if !dir.is_dir() {
        bail!("invalid .git target {}", dir.display());
    }
    Ok(dir.canonicalize()?)
}

fn is_plain_dir(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn is_plain_file(p: &Path) -> bool {
    p.symlink_metadata().is_ok_and(|m| m.is_file())
}

fn plain_dir(path: &Path) -> Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        bail!("not a plain Git directory: {}", path.display());
    }
    Ok(())
}

fn write(path: &Path, data: &str) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, data.as_bytes(), "git", None, false)
}

/// Repair older live FUSE worktrees whose `config.worktree` configured Layr's fsmonitor hook
/// without `fsmonitor.allowRemote`, respecting any explicit `allowRemote` (including `false`).
fn ensure_fuse_allow_remote(dir: &Path) -> Result<()> {
    let path = dir.join("config.worktree");
    let Ok(raw) = fs::read_to_string(&path) else { return Ok(()) };
    let (mut layr_hook, mut has_allow) = (false, false);
    if !crate::git_remotes::scan_simple_git_config(&raw, |sec, key, val| {
        if sec == "core" && key == "fsmonitor" {
            layr_hook = val.is_some_and(|v| v.contains("git fsmonitor"));
        } else if sec == "fsmonitor" && key == "allowremote" {
            has_allow = true;
        }
        true
    }) {
        return Ok(());
    }
    if layr_hook && !has_allow {
        write(&path, &format!("{raw}{}[fsmonitor]\n\tallowRemote = true\n", if raw.ends_with('\n') { "" } else { "\n" }))?;
    }
    Ok(())
}

pub(crate) enum WorktreeUndo {
    Reattach(LineRecord),
    Release(LineRecord),
}

impl Repo {
    pub fn common_git(&self) -> PathBuf {
        self.project_dir.join("common.git")
    }

    pub(crate) fn has_valid_common_git_dir(project_dir: &Path) -> bool {
        let common = project_dir.join("common.git");
        is_plain_dir(&common) && is_plain_file(&common.join("HEAD")) && is_plain_dir(&common.join("worktrees"))
    }

    /// `layr sys doctor` label. Open refuses the retired layout, see [`Self::require_common_git`].
    pub fn git_layout(home: &Path, project: &str) -> &'static str {
        let pdir = home.join("projects").join(project);
        if pdir.join("common.git.migrating").symlink_metadata().is_ok()
            || pdir.join("common.git.staging").symlink_metadata().is_ok()
        {
            return "incomplete Git migration (common.git.migrating present; finish with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`)";
        }
        if !Self::has_valid_common_git_dir(&pdir) {
            if pdir.join("common.git").symlink_metadata().is_ok() {
                return "incomplete common.git store (missing HEAD or worktrees; repair with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`)";
            }
            return "retired per-line .git mirrors (migrate with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`)";
        }
        for e in fs::read_dir(pdir.join("common.git/worktrees")).ok().into_iter().flatten().flatten() {
            let reg = e.path();
            if is_plain_dir(&reg) && (!is_plain_file(&reg.join("HEAD")) || !is_plain_file(&reg.join("gitdir"))) {
                return "incomplete common.git worktree registration (missing registration dir or HEAD)";
            }
        }
        for e in fs::read_dir(pdir.join("lines")).ok().into_iter().flatten().flatten() {
            let dot_git = e.path().join(".git");
            let Ok(m) = dot_git.symlink_metadata() else {
                continue;
            };
            if m.is_dir() {
                return "mixed common.git + standalone per-line .git dir (migrate with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`)";
            }
            let raw = if m.is_file() {
                fs::read_to_string(&dot_git)
                    .ok()
                    .and_then(|s| s.lines().next()?.strip_prefix("gitdir:").map(|t| PathBuf::from(t.trim())))
            } else if m.is_symlink() {
                fs::read_link(&dot_git).ok()
            } else {
                None
            };
            if let Some(tp) = raw.map(|tp| e.path().join(tp))
                && !(is_plain_dir(&tp) && is_plain_file(&tp.join("HEAD")))
            {
                return "incomplete common.git worktree registration (missing registration dir or HEAD)";
            }
        }
        "shared common.git"
    }

    pub(crate) fn require_common_git_dir(project_dir: &Path, project: &str) -> Result<()> {
        if !Self::has_valid_common_git_dir(project_dir) {
            bail!(
                "project '{project}' still uses legacy per-line .git mirrors or an incomplete common.git store (retired in v2.23.1); \
                 migrate once with layr v2.23.0: \
                 `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`"
            );
        }
        Ok(())
    }

    pub(crate) fn init_common_git(&self) -> Result<()> {
        let dir = self.common_git();
        fs::create_dir(&dir)?;
        self.init_git_store_at(&dir)
    }

    pub(crate) fn init_git_store_at(&self, dir: &Path) -> Result<()> {
        let algo = self.git_hash_algo();
        for p in ["objects/info", "refs/heads", "refs/tags", "logs/refs", "worktrees", "info"] {
            fs::create_dir_all(dir.join(p))?;
        }
        fs::write(dir.join("HEAD"), "ref: refs/heads/main\n")?;
        let ext_fmt = match algo {
            GitHashAlgo::Sha1 => "",
            GitHashAlgo::Sha256 => "\tobjectFormat = sha256\n",
        };
        fs::write(
            dir.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tcheckStat = minimal\n\tsplitIndex = true\n\tlogAllRefUpdates = true\n[extensions]\n\tworktreeConfig = true\n{ext_fmt}"
            ),
        )?;
        fs::write(dir.join("config.worktree"), "[core]\n\tbare = true\n")?;
        let obj_dir = self.pool.git_objects_dir_for(algo);
        fs::create_dir_all(&obj_dir)?;
        git::write_alternates_atomic(&dir.join("objects/info/alternates"), &format!("{}\n", obj_dir.display()))
    }

    pub(crate) fn is_git_layer_tx(tx: &rusqlite::Connection, layer: &str) -> Result<bool> {
        if layer == crate::MAIN_LAYER {
            return Ok(true);
        }
        let vis: Option<String> =
            tx.query_row("SELECT visibility FROM layers WHERE name = ?1", rusqlite::params![layer], |r| r.get(0)).optional()?;
        Ok(matches!(vis.as_deref(), Some("public" | "git")))
    }

    /// Enforce that this project's on-disk Git hash algorithm matches `algo` while holding the
    /// SQLite write lock `tx`. Always re-reads `common.git/config` so stale `Repo` handles cannot
    /// race concurrent switches. When `allow_switch` is true and no Git commits/refs exist yet,
    /// switches `common.git` atomically under the write lock.
    pub fn ensure_git_hash_algo_tx(&self, tx: &rusqlite::Connection, algo: GitHashAlgo, allow_switch: bool) -> Result<()> {
        let common = self.common_git();
        let current = git::detect_git_hash_algo_from_config(&common)?;
        self.set_cached_git_hash_algo(current);
        if current == algo {
            let obj_dir = self.pool.git_objects_dir_for(algo);
            if !obj_dir.is_dir() {
                fs::create_dir_all(&obj_dir)?;
            }
            return Ok(());
        }
        if !allow_switch {
            bail!("refusing Git {algo} write: project '{}' uses Git {current}", self.project);
        }
        let has_commit: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM commits c
                LEFT JOIN layers l ON l.name = c.layer
                WHERE c.layer = 'main' OR l.visibility IN ('public', 'git') OR c.on_base IS NOT NULL
            )",
            [],
            |r| r.get(0),
        )?;
        let has_ref: bool = !has_commit
            && tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM refs r
                    LEFT JOIN layers l ON l.name = r.layer
                    WHERE r.layer = 'main' OR l.visibility IN ('public', 'git')
                )",
                [],
                |r| r.get(0),
            )?;
        if has_commit || has_ref {
            bail!(
                "cannot switch project '{}' from Git {current} to {algo}: repository already has Git commits or refs",
                self.project
            );
        }
        let cfg_path = common.join("config");
        let raw = fs::read_to_string(&cfg_path).with_context(|| format!("read {}", cfg_path.display()))?;
        let updated = git::set_git_config_object_format(&raw, algo);
        layr_objects::fsutil::write_file_atomic(&cfg_path, updated.as_bytes(), "git-config", None, false)?;
        let obj_dir = self.pool.git_objects_dir_for(algo);
        fs::create_dir_all(&obj_dir)?;
        git::write_alternates_atomic(&common.join("objects/info/alternates"), &format!("{}\n", obj_dir.display()))?;
        if let Ok(entries) = fs::read_dir(common.join("worktrees")) {
            for wt in entries.flatten() {
                let wt_dir = wt.path();
                let _ = fs::remove_file(wt_dir.join("index"));
                if let Ok(files) = fs::read_dir(&wt_dir) {
                    for f in files.flatten() {
                        if f.file_name().to_str().is_some_and(|n| n.starts_with("sharedindex.")) {
                            let _ = fs::remove_file(f.path());
                        }
                    }
                }
            }
        }
        self.set_cached_git_hash_algo(algo);
        Ok(())
    }

    /// Configure the project's canonical Git hash algorithm (`sha1` or `sha256`).
    /// Allowed when the project already uses `algo`, or when no Git commits/refs exist yet.
    pub fn configure_git_hash_algo(&self, algo: GitHashAlgo) -> Result<()> {
        self.db.write(|tx| self.ensure_git_hash_algo_tx(tx, algo, true))
    }

    pub fn line_git_dir(&self, line: &LineRecord) -> PathBuf {
        self.common_git().join("worktrees").join(line.storage_key())
    }

    pub(crate) fn registration_id(line: &LineRecord) -> Result<&str> {
        if Self::line_attached_ref(line) != format!("refs/heads/{}", line.name) {
            bail!("unexpected attached branch for {}", line.name);
        }
        let id = line.storage_id.as_deref().context("missing Git worktree id")?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            bail!("invalid Git worktree id");
        }
        Ok(id)
    }

    fn validated_common_git(&self) -> Result<PathBuf> {
        let common = self.common_git();
        plain_dir(&common)?;
        plain_dir(&common.join("worktrees"))?;
        Ok(common)
    }

    pub(crate) fn registration_path(&self, line: &LineRecord) -> Result<PathBuf> {
        let id = Self::registration_id(line)?;
        Ok(self.validated_common_git()?.join("worktrees").join(id))
    }

    pub(crate) fn checked_git_dir(&self, line: &LineRecord, root: &Path) -> Result<PathBuf> {
        let dir = self.registration_path(line)?;
        plain_dir(&dir)?;
        for file in ["locked", "commondir", "gitdir"] {
            if !dir.join(file).symlink_metadata()?.is_file() {
                bail!("invalid worktree {file}");
            }
        }
        if dir.join("HEAD").symlink_metadata().is_ok_and(|m| !m.is_file()) {
            bail!("invalid worktree HEAD");
        }
        if fs::read_to_string(dir.join("commondir"))?.trim() != "../.." {
            bail!("invalid Git commondir");
        }
        let dot_git = root.join(".git");
        let dot_meta = dot_git.symlink_metadata();
        if (line.mount_kind != "fuse" || !self.vfs_offline(line) || dot_meta.is_ok())
            && (dot_meta?.is_symlink() != (line.mount_kind == "fuse") || resolve_line_git_dir(root)? != dir.canonicalize()?)
        {
            bail!("line '{}' has a modified .git link", line.name);
        }
        Ok(dir)
    }

    pub(crate) fn relink_worktree(&self, line: &LineRecord, root: &Path) -> Result<()> {
        let dir = self.checked_git_dir(line, root)?;
        if !is_plain_file(&dir.join("HEAD")) {
            bail!("missing .git/HEAD in {}; restore .git/HEAD or inspect .git", dir.display());
        }
        let back = dir.join("gitdir");
        let value = format!("{}\n", root.join(".git").display());
        if fs::read_to_string(&back)? != value {
            write(&back, &value)?;
        }
        if line.mount_kind == "fuse"
            && let Err(e) = ensure_fuse_allow_remote(&dir)
        {
            eprintln!("warning: could not repair fsmonitor.allowRemote for '{}': {e:#}", line.name);
        }
        Ok(())
    }

    /// Check all registered HEADs, including user-created Git worktrees and
    /// offline mounts. Git update-ref alone ignores checkout ownership.
    pub(crate) fn check_branch_owner(&self, name: &str, owner: Option<&Path>) -> Result<()> {
        if !name.starts_with("refs/heads/") {
            return Ok(());
        }
        let common = self.validated_common_git()?;
        for (dir, other) in worktree_heads(&common, owner)? {
            if collides(name, &other) {
                bail!("Git branch {name} conflicts with {other} checked out in {}", dir.display());
            }
        }
        Ok(())
    }

    pub(crate) fn linked_worktree_heads(dg: &Path) -> Result<HashSet<String>> {
        Ok(worktree_heads(dg, None)?.into_iter().map(|(_, head)| head).collect())
    }

    fn list_branch_refs(&self, common: &Path) -> Result<Vec<String>> {
        if let Some(refs) = git::list_loose_and_packed_refs(common, "refs/heads") {
            return Ok(refs);
        }
        let raw = Self::run_git_stdout("--git-dir", common, &["for-each-ref", "--format=%(refname)", "refs/heads"])?;
        Ok(raw.lines().map(str::to_owned).collect())
    }

    fn register_worktree(&self, line: &LineRecord, dir: &Path) -> Result<()> {
        let root = Path::new(&line.path);
        let branch = Self::line_attached_ref(line);
        self.check_branch_owner(&branch, None)?;
        let common = self.common_git();
        let refs = self.list_branch_refs(&common)?;
        let mut detached = git::validate_strict_git_ref_name(&branch).is_err();
        for other in refs.iter().filter(|r| collides(&branch, r)) {
            if other.starts_with(&format!("{branch}/")) && self.get_ref("main", other)?.is_some() {
                detached = true;
            } else {
                bail!("Git branch {branch} conflicts with existing {other}");
            }
        }
        let head = if detached {
            format!("{}\n", line.layer_heads.get("main").context("cannot detach an unborn line")?)
        } else {
            format!("ref: {branch}\n")
        };
        // Publish a complete, already locked registration. Never expose a
        // commondir outside worktrees to a workspace or to a Git writer.
        let tmp = common.join(format!("register-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&tmp)?;
        let result = (|| -> Result<()> {
            fs::write(tmp.join("locked"), "Managed by Layr\n")?;
            fs::write(tmp.join("commondir"), "../..\n")?;
            fs::write(tmp.join("gitdir"), format!("{}\n", root.join(".git").display()))?;
            fs::write(tmp.join("HEAD"), head)?;
            if detached {
                fs::write(tmp.join("layr-detached"), &branch)?;
            }
            let worktree_cfg = if line.mount_kind == "fuse" {
                let hook = git::current_live_fsmonitor_hook(&self.home, &self.project, &line.name)
                    .unwrap_or_else(|| "layr git fsmonitor".into());
                git::live_worktree_config(&hook)
            } else {
                "[core]\n\tfsmonitor = false\n".into()
            };
            fs::write(tmp.join("config.worktree"), worktree_cfg)?;
            fs::rename(&tmp, dir)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(tmp);
        }
        result?;
        if line.mount_kind != "fuse" {
            let target =
                if line.is_attached { dir.to_owned() } else { Path::new("../../common.git/worktrees").join(line.storage_key()) };
            use std::io::Write;
            writeln!(fs::File::create_new(root.join(".git"))?, "gitdir: {}", target.display())?;
        }
        Ok(())
    }

    pub(crate) fn sync_worktree(&self, line: &LineRecord, expected: Option<Option<&str>>, publish: bool) -> Result<()> {
        self.sync_worktree_with_hints(line, expected, publish, None, None)
    }

    pub(crate) fn sync_worktree_with_hints(
        &self,
        line: &LineRecord,
        expected: Option<Option<&str>>,
        publish: bool,
        stat_hint: Option<&HashMap<String, crate::stat_cache::StatEntry>>,
        tree_hint: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
    ) -> Result<()> {
        let dir = self.registration_path(line)?;
        let root = Path::new(&line.path);
        let fresh = !dir.try_exists()?;
        if !publish && !fresh {
            bail!("Git worktree registration already exists");
        }
        if fresh {
            self.register_worktree(line, &dir)?;
        } else {
            self.relink_worktree(line, root)?;
        }
        let branch = Self::line_attached_ref(line);
        self.check_branch_owner(&branch, Some(&dir))?;
        if !self.sync_git_alternates_if_stale() {
            bail!("invalid Git alternates");
        }
        let oid = line.layer_heads.get("main").map(|s| GitOid::from_hex(s)).transpose()?;
        let work = if fresh && line.mount_kind == "fuse" { &dir } else { root };
        let synced = git::read_synced_index_head_checked(&dir)?;
        let old = if fresh { Some(None) } else { Some(expected.unwrap_or(synced.as_deref())) };
        let hook = (line.mount_kind == "fuse")
            .then(|| git::current_live_fsmonitor_hook(&self.home, &self.project, &line.name))
            .flatten();
        let tree_of = |h: &str| self.get_commit(h).ok().flatten().and_then(|c| GitOid::from_hex(&c.tree_id).ok());
        let verified_prev = old
            .flatten()
            .and_then(|o| crate::git_index::verified_index_for(&dir, o).map(|(s, strict)| (o, tree_of(o), s, strict)));
        let new_tree = line.layer_heads.get("main").and_then(|h| tree_of(h));
        git::sync_index(
            work,
            &dir,
            &line.name,
            oid.as_ref(),
            old,
            Some(&self.common_git()),
            publish,
            hook.as_deref(),
            Some(&self.pool),
            verified_prev,
            new_tree,
            stat_hint,
            tree_hint,
        )?;
        self.sync_git_dir_remotes(&self.common_git());
        if work != dir {
            self.sync_git_dir_cache_excludes(root, &dir);
        }
        Ok(())
    }

    pub fn prepare_fuse_git(&self, line: &LineRecord) -> Result<PathBuf> {
        let dir = self.line_git_dir(line);
        let path = self.registration_path(line)?;
        if path.try_exists()? {
            bail!("Git worktree registration already exists");
        }
        if let Err(e) = self.sync_worktree(line, None, false) {
            if path.try_exists()? {
                fs::remove_dir_all(path)?;
            }
            return Err(e);
        }
        Ok(dir)
    }

    /// A failed mount may still use the backing files. Release only its unpublished branch.
    pub fn abandon_fuse_git(&self, line: &LineRecord) -> Result<()> {
        let dir = self.registration_path(line)?;
        plain_dir(&dir)?;
        let branch = Self::line_attached_ref(line);
        let head = dir.join("HEAD");
        if !head.symlink_metadata()?.is_file() {
            bail!("invalid worktree HEAD");
        }
        if parse_worktree_head(&fs::read_to_string(head)?)?.is_none() {
            return Ok(());
        }
        if let Some(tip) = line.layer_heads.get("main") {
            git::detach_head(&dir, &branch, tip, None)
        } else {
            git::replace_symbolic_head(&dir, &branch, &format!("ref: refs/layr/unborn/{}", line.storage_key()))
        }
    }

    /// Publish only once preparation, copy verification and SQLite constraints
    /// have succeeded. A failed fork must never claim a branch on a retry.
    pub(crate) fn publish_new_branch(&self, line: &LineRecord) -> Result<bool> {
        let dir = self.registration_path(line)?;
        let name = Self::line_attached_ref(line);
        self.check_branch_owner(&name, Some(&dir))?;
        let head = fs::read_to_string(dir.join("HEAD"))?;
        if git::is_expected_detached_branch(&dir, &name) {
            if Some(head.trim()) != line.layer_heads.get("main").map(String::as_str) {
                bail!("detached HEAD moved during fork");
            }
        } else {
            if head.trim() != format!("ref: {name}") {
                bail!("Git HEAD moved during fork");
            }
            if let Some(oid) = line.layer_heads.get("main") {
                git::update_refs(&self.common_git(), [(name.as_str(), Some(oid.as_str()), "")].into_iter())?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Keep a detached checkout usable until retirement succeeds, including
    /// external workspaces which are never retired by Layr.
    pub(crate) fn release_worktree(&self, line: &LineRecord, oid: Option<&str>, force: bool) -> Result<()> {
        if force && line.storage_id.is_none() {
            return Ok(());
        }
        let dir = self.registration_path(line)?;
        let name = Self::line_attached_ref(line);
        self.check_branch_owner(&name, Some(&dir))?;
        let missing = force && !dir.try_exists()?;
        let attached = if missing {
            false
        } else {
            plain_dir(&dir)?;
            if git::is_expected_detached_branch(&dir, &name) {
                return Ok(());
            }
            if !dir.join("HEAD").symlink_metadata()?.is_file() {
                bail!("invalid worktree HEAD");
            }
            let raw = fs::read_to_string(dir.join("HEAD"))?;
            raw.trim().strip_prefix("ref:").map(str::trim) == Some(&name)
        };
        if !attached && !force {
            bail!("Git HEAD moved before closing {}", line.name);
        }
        if force {
            if git::validate_strict_git_ref_name(&name).is_err() {
                return Ok(());
            }
            let refs = Self::run_git_stdout(
                "--git-dir",
                &self.common_git(),
                &["for-each-ref", "--format=%(refname) %(objectname)", &name],
            )?;
            let actual = refs.lines().filter_map(|s| s.split_once(' ')).find(|(n, _)| *n == name).map(|(_, o)| o);
            if actual != oid {
                // Leave a native branch untouched, even on an originally unborn line.
                if attached && let Some(tip) = actual.or(oid) {
                    git::detach_head(&dir, &name, tip, actual)?;
                }
                if actual.is_some() {
                    eprintln!("warning: preserving independent Git ref {name} in {}", self.common_git().display());
                }
                return Ok(());
            }
        }
        if let Some(old) = oid {
            if attached {
                return git::detach_and_delete(&self.common_git(), line.storage_key(), &name, old);
            }
            git::update_refs(&self.common_git(), [(name.as_str(), None, old)].into_iter())?;
        } else if attached {
            if git::resolve_git_head_checked(&dir, Some(&self.pool), Some(&self.db))?.is_some() {
                bail!("Git branch {name} has a native commit");
            }
            git::set_symbolic_head(&dir, &format!("refs/layr/unborn/{}", line.storage_key()))?;
        }
        Ok(())
    }

    /// Roll back completed Git operations in reverse order if SQLite fails.
    pub(crate) fn with_worktree_rollback<T>(&self, f: impl FnOnce(&mut Vec<WorktreeUndo>) -> Result<T>) -> Result<T> {
        let mut changes = Vec::new();
        f(&mut changes).map_err(|mut err| {
            for change in changes.into_iter().rev() {
                let rollback = match &change {
                    WorktreeUndo::Reattach(line) => self.reattach_worktree(line),
                    WorktreeUndo::Release(line) => {
                        self.release_worktree(line, line.layer_heads.get("main").map(String::as_str), false)
                    }
                };
                if let Err(e) = rollback {
                    err = err.context(format!("also failed to restore Git state: {e:#}"));
                }
            }
            err
        })
    }

    pub(crate) fn reattach_worktree(&self, line: &LineRecord) -> Result<()> {
        let dir = self.checked_git_dir(line, Path::new(&line.path))?;
        let name = Self::line_attached_ref(line);
        if git::is_expected_detached_branch(&dir, &name) {
            return Ok(());
        }
        self.check_branch_owner(&name, Some(&dir))?;
        git::reattach_head(&dir, line.storage_key(), &name, line.layer_heads.get("main").map(String::as_str))
    }

    pub(crate) fn sync_common_refs(&self, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        let dg = self.common_git();
        plain_dir(&dg)?;
        let mut checked_out = Self::linked_worktree_heads(&dg)?;
        let mut detached = HashSet::new();
        // Native switches must not give up a line's original branch. A line
        // detached for a namespace collision reserves only its exact name.
        if names.is_empty() || names.iter().any(|name| name.starts_with("refs/heads/")) {
            for line in self.list_lines_with_archived()? {
                let name = Self::line_attached_ref(&line);
                if line.storage_id.is_some() && git::is_expected_detached_branch(&self.registration_path(&line)?, &name) {
                    detached.insert(name.to_lowercase());
                } else {
                    checked_out.insert(name);
                }
            }
        }
        let allowed = |n: &str| {
            Self::mirrorable_ref(n) && !detached.contains(&n.to_lowercase()) && !checked_out.iter().any(|r| collides(n, r))
        };
        let refs = if names.is_empty() {
            self.list_refs(Some("main"), None)?
        } else {
            names.iter().map(|n| self.get_ref("main", n)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect()
        };
        let refs: Vec<_> = refs.into_iter().filter(|r| allowed(&r.name)).collect();
        let prune: Vec<_> = removed.iter().filter(|(n, _)| allowed(n)).cloned().collect();
        self.mirror_git_refs(&dg, names, &refs, &prune)
    }

    fn can_overwrite_mirror_ref(&self, name: &str, old: &str) -> Result<bool> {
        if self.get_commit(old)?.is_none() {
            return Ok(false);
        }
        if !name.starts_with("refs/heads/") || name == crate::repo::MAIN_REF {
            return Ok(true);
        }
        let lines = self.list_lines_with_archived()?;
        let Some(owner) = lines.iter().find(|l| Self::line_attached_ref(l) == name) else {
            return Ok(true);
        };
        self.db.read(|conn| Ok(Self::line_written_ref_oids_tx(conn, owner, name)?.contains(old)))
    }

    /// One Git read per store, including packed refs. An old tip outside
    /// Layr's history belongs to native Git. CAS protects concurrent updates.
    pub(crate) fn mirror_git_refs(
        &self,
        dg: &Path,
        scopes: &[&str],
        refs: &[crate::model::RefRecord],
        prune: &[(String, HashSet<String>)],
    ) -> Result<()> {
        if refs.is_empty() && prune.is_empty() {
            return Ok(());
        }
        let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
        if dg != self.common_git() {
            args.extend_from_slice(scopes);
        }
        let raw = Self::run_git_stdout("--git-dir", dg, &args)?;
        let current: BTreeMap<_, _> = raw.lines().filter_map(|s| s.split_once(' ')).collect();
        let mut edits = Vec::new();
        for (name, allowed) in prune {
            if let Some(&cur) = current.get(name.as_str()) {
                if allowed.contains(cur) {
                    edits.push((name.as_str(), None, cur));
                } else {
                    eprintln!("warning: preserving independent Git ref {name} in {}", dg.display());
                }
            }
        }
        for r in refs {
            let old = current.get(r.name.as_str()).copied().unwrap_or("");
            if old == r.target_oid || git::validate_strict_git_ref_name(&r.name).is_err() {
                continue;
            }
            if !old.is_empty() && !self.can_overwrite_mirror_ref(&r.name, old)? {
                eprintln!("warning: preserving independent Git ref {} in {}", r.name, dg.display());
            } else {
                edits.push((r.name.as_str(), Some(r.target_oid.as_str()), old));
            }
        }
        if dg == self.common_git() {
            let mut names: HashSet<_> = current.keys().copied().collect();
            for &(name, new, _) in &edits {
                if new.is_some()
                    && names.insert(name)
                    && let Some(other) = names.iter().find(|&&n| n != name && collides(name, n))
                {
                    bail!("Git ref {name} conflicts with {other}");
                }
            }
            return git::update_refs(dg, edits.into_iter());
        }
        if !edits.is_empty() {
            git::update_mirrors(dg, edits.into_iter());
        }
        Ok(())
    }
}

pub(crate) fn collides(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

pub(crate) fn parse_worktree_head(raw: &str) -> Result<Option<&str>> {
    let value = raw.trim();
    if let Some(name) = value.strip_prefix("ref:").map(str::trim) {
        git::validate_strict_git_ref_name(name)?;
        return Ok(Some(name));
    }
    if !(value.len() == 40 || value.len() == 64) || GitOid::from_hex(value)?.is_zero() {
        bail!("invalid worktree HEAD");
    }
    Ok(None)
}

fn worktree_heads(common: &Path, owner: Option<&Path>) -> Result<Vec<(PathBuf, String)>> {
    let root = common.join("worktrees");
    let mut heads = Vec::new();
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(heads),
        Err(e) => return Err(e.into()),
    };
    visit_worktrees(entries, owner, |dir| {
        let path = dir.join("HEAD");
        if !path.symlink_metadata()?.is_file() {
            bail!("invalid worktree registration");
        }
        if let Some(head) = parse_worktree_head(&fs::read_to_string(path)?)? {
            heads.push((dir.to_owned(), head.to_owned()));
        }
        Ok(())
    })?;
    Ok(heads)
}

/// Closing a sibling can remove its registration between read_dir and any file read.
pub(crate) fn visit_worktrees(
    entries: fs::ReadDir,
    owner: Option<&Path>,
    mut inspect: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    for entry in entries {
        let dir = entry?.path();
        if Some(dir.as_path()) == owner {
            continue;
        }
        let mut read = || -> Result<()> {
            let meta = dir.symlink_metadata()?;
            if meta.is_file() && dir.ends_with(".DS_Store") {
                return Ok(());
            }
            if !meta.is_dir() {
                bail!("invalid worktree registration");
            }
            inspect(&dir)
        };
        if let Err(e) = read() {
            if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) && !dir.try_exists()? {
                continue;
            }
            return Err(e.context(format!("inspect worktree {}", dir.display())));
        }
    }
    Ok(())
}

#[cfg(test)]
mod fsmonitor_config_tests {
    use super::ensure_fuse_allow_remote;
    use crate::git;
    use std::fs;

    #[test]
    fn ensure_fuse_allow_remote_repairs_layr_hook_only_when_unset() {
        let dir = std::env::temp_dir().join(format!("layr-allow-remote-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.worktree");

        // 1. Old Layr worktree config without allowRemote gets repaired.
        fs::write(&cfg, "[core]\n\tfsmonitor = '/usr/bin/layr' --project 'p' git fsmonitor\n\tfsmonitorHookVersion = 2\n")
            .unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        let body = fs::read_to_string(&cfg).unwrap();
        assert!(body.contains("[fsmonitor]\n\tallowRemote = true\n"), "{body}");
        // Idempotent second call.
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), body);

        // 2. Explicit allowRemote = false is respected.
        let explicit_false = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor]\n\tallowRemote = false\n";
        fs::write(&cfg, explicit_false).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), explicit_false);

        // 3. Inline-section and valueless allowRemote are both respected (fail closed).
        let inline = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor] allowRemote = false\n";
        fs::write(&cfg, inline).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), inline);

        let valueless = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor]\n\tallowRemote\n";
        fs::write(&cfg, valueless).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), valueless);

        // 4. Disabled or non-Layr hook is left alone.
        let disabled = "[core]\n\tfsmonitor = false\n";
        fs::write(&cfg, disabled).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), disabled);

        // 5. live_worktree_config round-trips through real `git config --file` with quotes & escapes.
        let hook = "'/tmp/o'\\''connor/layr' --line 'a \"b\" #1;2' git fsmonitor";
        let quoted = git::live_worktree_config(hook);
        fs::write(&cfg, &quoted).unwrap();
        let got_hook = git::clean_git_cmd().args(["config", "--file"]).arg(&cfg).arg("core.fsmonitor").output().unwrap();
        assert!(got_hook.status.success(), "{got_hook:?}");
        assert_eq!(String::from_utf8_lossy(&got_hook.stdout).trim_end_matches('\n'), hook);
        let got_allow =
            git::clean_git_cmd().args(["config", "--file"]).arg(&cfg).args(["--bool", "fsmonitor.allowRemote"]).output().unwrap();
        assert!(got_allow.status.success(), "{got_allow:?}");
        assert_eq!(String::from_utf8_lossy(&got_allow.stdout).trim(), "true");
        let _ = fs::remove_dir_all(&dir);
    }
}
