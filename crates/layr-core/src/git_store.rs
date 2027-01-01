//! Each project uses one shared bare Git repository (`common.git`) with linked worktrees.
//! The workspace is never authoritative for the location of writable Git metadata.
use crate::{
    LineRecord, MAIN_LAYER, RefRecord, Repo,
    git::{self, is_expected_detached_branch, update_refs, validate_strict_git_ref_name},
    git_index,
    git_remotes::scan_simple_git_config,
    repo::MAIN_REF,
    repo_merge::GitTreeLeaf,
    stat_cache::StatEntry,
};
use anyhow::{Context, Result, bail};
use layr_objects::{GitHashAlgo, GitOid, fsutil};
use rusqlite::{Connection, OptionalExtension, Result as SqlResult, params};
use serde::Deserialize;
use serde_json::from_str;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, create_dir_all, read_dir, read_to_string},
    io::{ErrorKind, Read, Write},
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
        let file = fsutil::open_nofollow(&path, false, false)?;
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
    fsutil::write_file_atomic(path, data.as_bytes(), "git", None, false)
}

/// Repair older live FUSE worktrees whose `config.worktree` configured Layr's fsmonitor hook
/// without `fsmonitor.allowRemote`, respecting any explicit `allowRemote` (including `false`).
fn ensure_fuse_allow_remote(dir: &Path) -> Result<()> {
    let path = dir.join("config.worktree");
    let Ok(raw) = read_to_string(&path) else { return Ok(()) };
    let (mut layr_hook, mut has_allow) = (false, false);
    if !scan_simple_git_config(&raw, |sec, key, val| {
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

/// Result of reconciling remote-owned mirror refs inside a pull transaction.
#[derive(Default)]
pub struct MirrorReconcile {
    pub moved: Vec<(String, Option<String>, Option<String>)>,
    pub updated_main: Vec<(String, String)>,
    pub removed_main: Vec<(String, String)>,
    pub still_owned: HashSet<String>,
    pub kept: BTreeMap<String, (String, i64, String)>,
    pub updated_keys: BTreeMap<String, String>,
}

#[derive(Default)]
pub struct SyncRefsOutcome {
    skipped: Vec<(String, Option<String>)>,
    mismatched: Vec<String>,
    deleted_in_git: Vec<String>,
    failed_expected: Vec<(String, String)>,
    pub err: Option<String>,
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
        for e in read_dir(pdir.join("common.git/worktrees")).ok().into_iter().flatten().flatten() {
            let reg = e.path();
            if is_plain_dir(&reg) && (!is_plain_file(&reg.join("HEAD")) || !is_plain_file(&reg.join("gitdir"))) {
                return "incomplete common.git worktree registration (missing registration dir or HEAD)";
            }
        }
        for e in read_dir(pdir.join("lines")).ok().into_iter().flatten().flatten() {
            let dot_git = e.path().join(".git");
            let Ok(m) = dot_git.symlink_metadata() else {
                continue;
            };
            if m.is_dir() {
                return "mixed common.git + standalone per-line .git dir (migrate with layr v2.23.0: `layr sys update --version v2.23.0 --target /tmp/layr-2.23.0 && /tmp/layr-2.23.0 sys migrate-git --apply && rm /tmp/layr-2.23.0`)";
            }
            let raw = if m.is_file() {
                read_to_string(&dot_git)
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
            create_dir_all(dir.join(p))?;
        }
        let ext_fmt = if algo == GitHashAlgo::Sha256 { "\tobjectFormat = sha256\n" } else { "" };
        for (k, v) in [
            ("HEAD", "ref: refs/heads/main\n"),
            (
                "config",
                &format!(
                    "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tcheckStat = minimal\n\tsplitIndex = true\n\tlogAllRefUpdates = true\n[extensions]\n\tworktreeConfig = true\n{ext_fmt}"
                ),
            ),
            ("config.worktree", "[core]\n\tbare = true\n"),
        ] {
            fs::write(dir.join(k), v)?;
        }
        let obj_dir = self.pool.git_objects_dir_for(algo);
        create_dir_all(&obj_dir)?;
        git::write_alternates_atomic(&dir.join("objects/info/alternates"), &format!("{}\n", obj_dir.display()))
    }

    pub(crate) fn is_git_layer_tx(tx: &Connection, layer: &str) -> Result<bool> {
        if layer == MAIN_LAYER {
            return Ok(true);
        }
        let vis: Option<String> =
            tx.query_row("SELECT visibility FROM layers WHERE name = ?1", params![layer], |r| r.get(0)).optional()?;
        Ok(matches!(vis.as_deref(), Some("public" | "git")))
    }

    /// Enforce that this project's on-disk Git hash algorithm matches `algo` while holding the
    /// SQLite write lock `tx`. Always re-reads `common.git/config` so stale `Repo` handles cannot
    /// race concurrent switches. When `allow_switch` is true and no Git commits/refs exist yet,
    /// switches `common.git` atomically under the write lock.
    pub fn ensure_git_hash_algo_tx(&self, tx: &Connection, algo: GitHashAlgo, allow_switch: bool) -> Result<()> {
        let common = self.common_git();
        let current = git::detect_git_hash_algo_from_config(&common)?;
        self.set_cached_git_hash_algo(current);
        if current == algo {
            let obj_dir = self.pool.git_objects_dir_for(algo);
            if !obj_dir.is_dir() {
                create_dir_all(&obj_dir)?;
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
        let raw = read_to_string(&cfg_path).with_context(|| format!("read {}", cfg_path.display()))?;
        let updated = git::set_git_config_object_format(&raw, algo);
        fsutil::write_file_atomic(&cfg_path, updated.as_bytes(), "git-config", None, false)?;
        let obj_dir = self.pool.git_objects_dir_for(algo);
        create_dir_all(&obj_dir)?;
        git::write_alternates_atomic(&common.join("objects/info/alternates"), &format!("{}\n", obj_dir.display()))?;
        if let Ok(entries) = read_dir(common.join("worktrees")) {
            for wt in entries.flatten() {
                let wt_dir = wt.path();
                let _ = fs::remove_file(wt_dir.join("index"));
                if let Ok(files) = read_dir(&wt_dir) {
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
        if read_to_string(dir.join("commondir"))?.trim() != "../.." {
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
        if read_to_string(&back)? != value {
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
        let mut detached = validate_strict_git_ref_name(&branch).is_err();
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
        let tmp = common.join(format!("register-{}", git::new_v7()));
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
        stat_hint: Option<&HashMap<String, StatEntry>>,
        tree_hint: Option<&BTreeMap<String, GitTreeLeaf>>,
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
        let verified_prev =
            old.flatten().and_then(|o| git_index::verified_index_for(&dir, o).map(|(s, strict)| (o, tree_of(o), s, strict)));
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
        if parse_worktree_head(&read_to_string(head)?)?.is_none() {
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
        let head = read_to_string(dir.join("HEAD"))?;
        if is_expected_detached_branch(&dir, &name) {
            if Some(head.trim()) != line.layer_heads.get("main").map(String::as_str) {
                bail!("detached HEAD moved during fork");
            }
        } else {
            if head.trim() != format!("ref: {name}") {
                bail!("Git HEAD moved during fork");
            }
            if let Some(oid) = line.layer_heads.get("main") {
                update_refs(&self.common_git(), [(name.as_str(), Some(oid.as_str()), "")].into_iter())?;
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
            if is_expected_detached_branch(&dir, &name) {
                return Ok(());
            }
            if !dir.join("HEAD").symlink_metadata()?.is_file() {
                bail!("invalid worktree HEAD");
            }
            let raw = read_to_string(dir.join("HEAD"))?;
            raw.trim().strip_prefix("ref:").map(str::trim) == Some(&name)
        };
        if !attached && !force {
            bail!("Git HEAD moved before closing {}", line.name);
        }
        if force {
            if validate_strict_git_ref_name(&name).is_err() {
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
            update_refs(&self.common_git(), [(name.as_str(), None, old)].into_iter())?;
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
        let mut changes = vec![];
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
        if is_expected_detached_branch(&dir, &name) {
            return Ok(());
        }
        self.check_branch_owner(&name, Some(&dir))?;
        git::reattach_head(&dir, line.storage_key(), &name, line.layer_heads.get("main").map(String::as_str))
    }

    pub fn common_git_refs(&self) -> Result<HashMap<String, String>> {
        let dg = self.common_git();
        if !dg.is_dir() {
            return Ok(HashMap::new());
        }
        let raw = Self::run_git_stdout("--git-dir", &dg, &["for-each-ref", "--format=%(refname) %(objectname)"])?;
        Ok(raw.lines().filter_map(|s| s.split_once(' ')).map(|(n, o)| (n.to_owned(), o.to_owned())).collect())
    }

    /// Exclusive per-project lock serializing cursor load -> metadata/Git sync -> cursor save.
    pub fn lock_sync_cursors(&self) -> Result<fs::File> {
        let f = fs::OpenOptions::new().create(true).append(true).open(self.project_dir.join("sync_cursors.lock"))?;
        f.lock()?;
        Ok(f)
    }

    fn is_native_trackable_ref(name: &str) -> bool {
        Self::is_reconcilable_branch_ref(MAIN_LAYER, name) || name.starts_with("refs/tags/")
    }

    /// Project-wide `common.git` ref state stored atomically in `meta.sqlite`:
    /// - `pending_oid IS NULL` => native-Git-owned ref (never overwritten/deleted by mirror sync).
    /// - `pending_oid = Some(oid)` => pending Git repair carrying the original expected old OID.
    pub fn load_git_ref_state_tx(conn: &Connection) -> Result<(BTreeSet<String>, BTreeMap<String, String>)> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'git_ref_state')",
            [],
            |r| r.get(0),
        )?;
        let (mut native, mut pending) = (BTreeSet::new(), BTreeMap::new());
        if !exists {
            return Ok((native, pending));
        }
        let mut stmt = conn.prepare("SELECT ref_name, pending_oid FROM git_ref_state")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let name: String = r.get(0)?;
            match r.get::<_, Option<String>>(1)? {
                None => {
                    native.insert(name);
                }
                Some(oid) => {
                    pending.insert(name, oid);
                }
            }
        }
        Ok((native, pending))
    }

    pub fn load_git_ref_state(&self) -> Result<(BTreeSet<String>, BTreeMap<String, String>)> {
        self.db.read(Self::load_git_ref_state_tx)
    }

    pub fn has_pending_git_refs(&self) -> Result<bool> {
        Ok(!self.load_git_ref_state()?.1.is_empty())
    }

    pub fn record_git_ref_state_tx(
        tx: &Connection,
        native: impl IntoIterator<Item = String>,
        pending: impl IntoIterator<Item = (String, String)>,
    ) -> Result<()> {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS git_ref_state (ref_name TEXT PRIMARY KEY, pending_oid TEXT);")?;
        for n in native {
            if Self::is_native_trackable_ref(&n) {
                tx.execute(
                    "INSERT INTO git_ref_state(ref_name, pending_oid) VALUES(?1, NULL)
                     ON CONFLICT(ref_name) DO UPDATE SET pending_oid = NULL",
                    params![n],
                )?;
            }
        }
        for (n, old) in pending {
            tx.execute("INSERT OR IGNORE INTO git_ref_state(ref_name, pending_oid) VALUES(?1, ?2)", params![n, old])?;
        }
        Ok(())
    }

    pub fn record_pull_git_ref_state_tx(
        tx: &Connection,
        rec: &MirrorReconcile,
        main_old_oids: &[(String, String)],
        detached_git: Vec<String>,
        allow_unhydrated: bool,
    ) -> Result<()> {
        let detached: HashSet<&str> = detached_git.iter().map(String::as_str).collect();
        let pending = rec
            .removed_main
            .iter()
            .chain(&rec.updated_main)
            .chain(main_old_oids)
            .filter(|(n, _)| !detached.contains(n.as_str()) && (!allow_unhydrated || n != MAIN_REF))
            .map(|(n, o)| (n.clone(), o.clone()))
            .collect::<Vec<_>>();
        Self::record_git_ref_state_tx(tx, detached_git, pending)
    }

    pub fn mirror_pushed_main_refs(&self, main_old_oids: &[(String, String)]) {
        if main_old_oids.is_empty() {
            return;
        }
        let names: Vec<&str> = main_old_oids.iter().map(|(n, _)| n.as_str()).collect();
        let exp: HashMap<&str, &str> = main_old_oids.iter().map(|(n, o)| (n.as_str(), o.as_str())).collect();
        if let Err(e) = self.sync_common_refs_expect(&names, &[], &exp) {
            eprintln!("warning: {names:?} not published to common.git: {e:#}");
        }
    }

    fn update_git_ref_state(
        &self,
        native: &[String],
        added_pending: &[(String, String)],
        cleared: &[(String, String)],
        reset_empty: &[String],
    ) -> Result<()> {
        self.db.write(|tx| {
            Self::record_git_ref_state_tx(tx, native.iter().cloned(), added_pending.iter().cloned())?;
            for (n, old) in cleared {
                tx.execute("DELETE FROM git_ref_state WHERE ref_name = ?1 AND pending_oid = ?2", params![n, old])?;
            }
            for n in reset_empty {
                tx.execute(
                    "INSERT INTO git_ref_state(ref_name, pending_oid) VALUES(?1, '')
                     ON CONFLICT(ref_name) DO UPDATE SET pending_oid = '' WHERE git_ref_state.pending_oid IS NOT NULL",
                    params![n],
                )?;
            }
            Ok(())
        })
    }

    pub fn sync_common_refs_expect(
        &self,
        names: &[&str],
        removed: &[(String, HashSet<String>)],
        expected_old: &HashMap<&str, &str>,
    ) -> Result<()> {
        let out = self.sync_common_refs_checked(names, removed, expected_old)?;
        if let Some(err) = out.err {
            bail!("{err}");
        }
        Ok(())
    }

    pub(crate) fn sync_common_refs(&self, names: &[&str], removed: &[(String, HashSet<String>)]) -> Result<()> {
        self.sync_common_refs_expect(names, removed, &HashMap::new())
    }

    pub fn sync_common_refs_checked(
        &self,
        names: &[&str],
        removed: &[(String, HashSet<String>)],
        expected_old: &HashMap<&str, &str>,
    ) -> Result<SyncRefsOutcome> {
        let dg = self.common_git();
        plain_dir(&dg)?;
        let (native, pending) = self.load_git_ref_state()?;
        let eff_removed: Vec<_> = removed
            .iter()
            .map(|(n, allowed)| (n.clone(), pending.get(n).map_or_else(|| allowed.clone(), |p| HashSet::from([p.clone()]))))
            .collect();
        let all = names.is_empty() && eff_removed.is_empty();
        let raw_refs = if all {
            self.list_refs(Some("main"), None)?
        } else {
            names.iter().map(|n| self.get_ref("main", n)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect()
        };
        let mut eff_expected: HashMap<&str, &str> = expected_old.clone();
        for r in &raw_refs {
            if let Some(p) = pending.get(&r.name) {
                eff_expected.insert(&r.name, p.as_str());
            }
        }
        let linked_wt = Self::linked_worktree_heads(&dg)?;
        let mut checked_out = linked_wt.clone();
        let (mut layr_line_refs, mut detached) = (HashSet::new(), HashSet::new());
        // Native switches must not give up a line's original branch. A line
        // detached for a namespace collision reserves only its exact name.
        if all
            || names.iter().any(|name| name.starts_with("refs/heads/"))
            || eff_removed.iter().any(|(name, _)| name.starts_with("refs/heads/"))
        {
            for line in self.list_lines_with_archived()? {
                let name = Self::line_attached_ref(&line);
                if line.storage_id.is_some() && is_expected_detached_branch(&self.registration_path(&line)?, &name) {
                    detached.insert(name.to_lowercase());
                } else {
                    layr_line_refs.insert(name.clone());
                    checked_out.insert(name);
                }
            }
        }
        // Check already-absent prunes and linked worktree / checked-out D/F collisions against
        // live Git refs BEFORE filtering so absent prunes clear pending state immediately and
        // native divergence in a worktree revokes mirror ownership even after worktree removal.
        let (mut wt_mismatched, mut co_skipped, mut added_pending) = (vec![], vec![], vec![]);
        let mut push_skip = |n: &str, exp: Option<&str>| {
            if !co_skipped.iter().any(|(s, _)| s == n) {
                co_skipped.push((n.to_owned(), exp.map(str::to_owned)));
            }
        };
        let native_wt_refs: HashSet<&str> =
            linked_wt.iter().filter(|r| !layr_line_refs.contains(*r) && !native.contains(*r)).map(String::as_str).collect();
        let cur_git = if !eff_removed.is_empty() || !native_wt_refs.is_empty() || !checked_out.is_empty() {
            self.common_git_refs()?
        } else {
            HashMap::new()
        };
        let (mut already_deleted, mut active_removed) = (vec![], vec![]);
        for (n, allowed_olds) in eff_removed {
            if native.contains(&n) {
                continue;
            }
            if cur_git.contains_key(&n) {
                active_removed.push((n, allowed_olds));
            } else {
                already_deleted.push(n);
            }
        }
        let base_ok = |n: &str| Self::mirrorable_ref(n) && !native.contains(n) && !detached.contains(&n.to_lowercase());
        let allowed = |n: &str| base_ok(n) && !checked_out.iter().any(|r| collides(n, r));
        let co_collides = |n: &str| base_ok(n) && checked_out.iter().any(|r| !n.eq_ignore_ascii_case(r) && collides(n, r));
        let warn_co = |n: &str| eprintln!("warning: skipping Git ref {n} in {} (conflicts with checked-out line)", dg.display());
        for r in &raw_refs {
            let n = r.name.as_str();
            let is_wt = native_wt_refs.contains(n);
            let is_co = !is_wt && co_collides(n);
            if !is_wt && !is_co {
                continue;
            }
            let old = cur_git.get(n).map(String::as_str).unwrap_or("");
            if eff_expected.get(n).map_or(is_wt && all && old != r.target_oid, |&exp| old != exp) {
                Self::preserve_ref(&dg, n, &mut wt_mismatched);
            } else if old != r.target_oid {
                if is_co {
                    warn_co(n);
                }
                push_skip(n, eff_expected.get(n).copied().or_else(|| (is_co && !all && old.is_empty()).then_some("")));
            }
        }
        for (n, allowed_olds) in &active_removed {
            let is_wt = native_wt_refs.contains(n.as_str());
            let is_co = !is_wt && co_collides(n);
            if !is_wt && !is_co {
                continue;
            }
            let c = cur_git[n].as_str();
            if !allowed_olds.contains(c) {
                Self::preserve_ref(&dg, n, &mut wt_mismatched);
            } else {
                if is_co {
                    warn_co(n);
                }
                push_skip(n, Some(c));
            }
        }
        let refs: Vec<_> = raw_refs.iter().filter(|r| allowed(&r.name)).cloned().collect();
        let prune: Vec<_> = active_removed.iter().filter(|(n, _)| allowed(n)).cloned().collect();
        let mut out = self.mirror_git_refs(&dg, names, &refs, &prune, &eff_expected, all)?;
        out.mismatched.extend(wt_mismatched);
        out.deleted_in_git.extend(already_deleted);
        out.skipped.extend(co_skipped);
        let (mut cleared, mut reset_empty) = (vec![], vec![]);
        let mis: HashSet<&str> = out.mismatched.iter().map(String::as_str).collect();
        let mut queue_pending = |n: &str, exp: &str| {
            if !pending.contains_key(n) && !mis.contains(n) {
                added_pending.push((n.to_owned(), exp.to_owned()));
            }
        };
        for m in &out.mismatched {
            if !Self::is_native_trackable_ref(m)
                && let Some(p) = pending.get(m)
            {
                cleared.push((m.clone(), p.clone()));
            }
        }
        let skip: HashSet<&str> = out.skipped.iter().map(|(s, _)| s.as_str()).collect();
        for (s, exp) in &out.skipped {
            if let Some(exp) = exp {
                queue_pending(s, exp);
            }
        }
        if out.err.is_some() {
            let del: HashSet<&str> = out.deleted_in_git.iter().map(String::as_str).collect();
            for d in &out.deleted_in_git {
                if self.get_ref(MAIN_LAYER, d)?.is_none() {
                    if let Some(p) = pending.get(d) {
                        cleared.push((d.clone(), p.clone()));
                    }
                } else {
                    reset_empty.push(d.clone());
                }
            }
            for (n, old) in &out.failed_expected {
                if !del.contains(n.as_str()) {
                    queue_pending(n, old);
                }
            }
        } else if !pending.is_empty() {
            for n in raw_refs
                .iter()
                .map(|r| r.name.as_str())
                .chain(active_removed.iter().map(|(n, _)| n.as_str()))
                .chain(out.deleted_in_git.iter().map(String::as_str))
            {
                if let Some(p) = pending.get(n)
                    && !skip.contains(n)
                    && !mis.contains(n)
                {
                    cleared.push((n.to_owned(), p.clone()));
                }
            }
        }
        if !out.mismatched.is_empty() || !added_pending.is_empty() || !cleared.is_empty() || !reset_empty.is_empty() {
            self.update_git_ref_state(&out.mismatched, &added_pending, &cleared, &reset_empty)?;
        }
        Ok(out)
    }

    fn preserve_ref(dg: &Path, name: &str, out: &mut Vec<String>) {
        eprintln!("warning: preserving independent Git ref {name} in {}", dg.display());
        out.push(name.to_owned());
    }

    /// One Git read per store, including packed refs. An old tip outside
    /// Layr's history belongs to native Git. CAS protects concurrent updates.
    pub(crate) fn mirror_git_refs(
        &self,
        dg: &Path,
        scopes: &[&str],
        refs: &[RefRecord],
        prune: &[(String, HashSet<String>)],
        expected_old: &HashMap<&str, &str>,
        strict_trackable: bool,
    ) -> Result<SyncRefsOutcome> {
        let mut out = SyncRefsOutcome::default();
        if refs.is_empty() && prune.is_empty() {
            return Ok(out);
        }
        let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
        if dg != self.common_git() {
            args.extend_from_slice(scopes);
        }
        let raw = Self::run_git_stdout("--git-dir", dg, &args)?;
        let current: BTreeMap<_, _> = raw.lines().filter_map(|s| s.split_once(' ')).collect();
        let mut edits = vec![];
        for (name, allowed) in prune {
            match current.get(name.as_str()) {
                Some(&cur) if allowed.contains(cur) => edits.push((name.as_str(), None, cur)),
                Some(_) => Self::preserve_ref(dg, name, &mut out.mismatched),
                None => out.deleted_in_git.push(name.clone()),
            }
        }
        for r in refs {
            let old = current.get(r.name.as_str()).copied().unwrap_or("");
            if validate_strict_git_ref_name(&r.name).is_err() {
                continue;
            }
            let exp_opt = expected_old.get(r.name.as_str()).copied();
            if let Some(exp) = exp_opt
                && old != exp
            {
                Self::preserve_ref(dg, &r.name, &mut out.mismatched);
                continue;
            }
            if old == r.target_oid {
                continue;
            }
            let cas_ok = exp_opt.is_some()
                || (!(strict_trackable && Self::is_native_trackable_ref(&r.name))
                    && (old.is_empty() || self.get_commit(old)?.is_some()));
            if !cas_ok {
                Self::preserve_ref(dg, &r.name, &mut out.mismatched);
            } else {
                edits.push((r.name.as_str(), Some(r.target_oid.as_str()), old));
            }
        }
        if dg == self.common_git() {
            let mut names: HashSet<_> = current.keys().copied().collect();
            let (mut del_names, mut df_split, mut kept_edits) = (vec![], false, vec![]);
            for &(name, new, old) in &edits {
                if new.is_none() {
                    names.remove(name);
                    del_names.push(name);
                    kept_edits.push((name, new, old));
                }
            }
            for &(name, new, old) in &edits {
                if new.is_some() {
                    if del_names.iter().any(|&d| collides(name, d)) {
                        df_split = true;
                    }
                    if let Some(&other) = names.iter().find(|&&n| n != name && collides(name, n)) {
                        eprintln!("warning: skipping Git ref {name} in {} (conflicts with {other})", dg.display());
                        out.skipped.push((name.to_owned(), Some(old.to_owned())));
                        continue;
                    }
                    names.insert(name);
                    kept_edits.push((name, new, old));
                }
            }
            let record_fail =
                |failed: &[(&str, Option<&str>, &str)]| failed.iter().map(|e| (e.0.to_owned(), e.2.to_owned())).collect();
            if df_split {
                let dels: Vec<_> = kept_edits.iter().copied().filter(|e| e.1.is_none()).collect();
                if let Err(e) = update_refs(dg, dels.iter().copied()) {
                    out.err = Some(format!("{e:#}"));
                    out.failed_expected = record_fail(&kept_edits);
                } else {
                    out.deleted_in_git.extend(dels.iter().map(|e| e.0.to_owned()));
                    let creates: Vec<_> = kept_edits.into_iter().filter(|e| e.1.is_some()).collect();
                    if let Err(e) = update_refs(dg, creates.iter().copied()) {
                        out.err = Some(format!("{e:#}"));
                        out.failed_expected = record_fail(&creates);
                    }
                }
            } else if let Err(e) = update_refs(dg, kept_edits.iter().copied()) {
                out.err = Some(format!("{e:#}"));
                out.failed_expected = record_fail(&kept_edits);
            }
            return Ok(out);
        }
        if !edits.is_empty()
            && let Err(e) = git::update_refs_inner(dg, edits.into_iter(), false, None)
        {
            eprintln!("warning: cannot update refs in {}: {e:#}", dg.display());
        }
        Ok(out)
    }

    /// True iff `(layer, name)` is a non-main canonical branch ref eligible for remote mirror tracking.
    pub fn is_reconcilable_branch_ref(layer: &str, name: &str) -> bool {
        if layer == MAIN_LAYER {
            name.starts_with("refs/heads/") && name != MAIN_REF
        } else {
            let prefix = format!("refs/layers/{layer}/heads/");
            name.strip_prefix(&prefix).is_some_and(|rest| !rest.is_empty() && rest != MAIN_LAYER)
        }
    }

    /// True iff `(layer, name)` is owned by a live/archived line or protected in `protections`.
    pub fn is_ref_owned_or_protected_tx(tx: &Connection, layer: &str, name: &str) -> Result<bool> {
        if Self::line_on_ref_tx(tx, layer, name)?.is_some() {
            return Ok(true);
        }
        Ok(layer == MAIN_LAYER
            && tx
                .query_row("SELECT EXISTS(SELECT 1 FROM protections WHERE ref_name = ?1)", [name], |row| row.get::<_, bool>(0))?)
    }

    /// Reconcile untouched, unowned mirror refs previously pulled from one remote inside an active
    /// pull transaction. Verifies continuous provenance via `op_log` so undone, locally recreated,
    /// or other-remote-created refs with the same OID are never deleted or rewritten.
    pub fn reconcile_mirror_refs_tx(
        tx: &Connection,
        prev: &BTreeMap<String, (String, i64, String)>,
        remote: &[RefRecord],
    ) -> Result<MirrorReconcile> {
        let mut out = MirrorReconcile::default();
        if prev.is_empty() {
            return Ok(out);
        }
        #[derive(Deserialize)]
        struct RefsSnap {
            refs: Vec<RefRecord>,
        }
        let min_seq = prev.values().map(|(_, seq, _)| *seq).min().unwrap_or(0);
        let mut st = tx.prepare("SELECT seq, op_id, before_json, after_json FROM op_log WHERE seq >= ?1 ORDER BY seq ASC")?;
        let ops: Vec<(i64, String, Option<RefsSnap>, Option<RefsSnap>)> = st
            .query_map([min_seq], |r| {
                let (b, a): (String, String) = (r.get(2)?, r.get(3)?);
                Ok((r.get(0)?, r.get(1)?, from_str(&b).ok(), from_str(&a).ok()))
            })?
            .collect::<SqlResult<_>>()?;
        let has_oid = |snap: &Option<RefsSnap>, layer: &str, name: &str, oid: &str| {
            snap.as_ref().is_some_and(|s| s.refs.iter().any(|r| r.layer == layer && r.name == name && r.target_oid == oid))
        };
        let remote_map: HashMap<(&str, &str), &RefRecord> =
            remote.iter().map(|r| ((r.layer.as_str(), r.name.as_str()), r)).collect();
        for (key, (prev_oid, last_seq, last_op_id)) in prev {
            let Some((layer, name)) = key.split_once('\0') else { continue };
            if !Self::is_reconcilable_branch_ref(layer, name) || Self::is_ref_owned_or_protected_tx(tx, layer, name)? {
                continue;
            }
            let Some((cur, false)) = Self::ref_state_conn(tx, layer, name)? else { continue };
            if cur != *prev_oid {
                continue;
            }
            let continuous =
                ops.iter().any(|(s, id, _, a)| s == last_seq && id == last_op_id && has_oid(a, layer, name, prev_oid))
                    && ops
                        .iter()
                        .filter(|(s, _, _, _)| s > last_seq)
                        .all(|(_, _, b, a)| has_oid(b, layer, name, prev_oid) && has_oid(a, layer, name, prev_oid));
            if !continuous {
                continue;
            }
            out.still_owned.insert(key.clone());
            match remote_map.get(&(layer, name)) {
                None => {
                    tx.execute(
                        "DELETE FROM refs WHERE layer = ?1 AND name = ?2 AND target_oid = ?3 AND immutable = 0",
                        params![layer, name, prev_oid],
                    )?;
                    out.moved.push((name.to_owned(), Some(prev_oid.clone()), None));
                    if layer == MAIN_LAYER {
                        out.removed_main.push((name.to_owned(), prev_oid.clone()));
                    }
                }
                Some(r)
                    if r.target_oid != *prev_oid
                        && !r.immutable
                        && tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM commits WHERE oid = ?1 AND layer = ?2)",
                            params![&r.target_oid, layer],
                            |row| row.get::<_, bool>(0),
                        )? =>
                {
                    tx.execute(Self::UPSERT_REF_SQL, params![layer, name, r.target_oid, 0i32, r.updated_at])?;
                    out.moved.push((name.to_owned(), Some(prev_oid.clone()), Some(r.target_oid.clone())));
                    if layer == MAIN_LAYER {
                        out.updated_main.push((name.to_owned(), prev_oid.clone()));
                    }
                    out.updated_keys.insert(key.clone(), r.target_oid.clone());
                }
                _ => {
                    out.kept.insert(key.clone(), (prev_oid.clone(), *last_seq, last_op_id.clone()));
                }
            }
        }
        Ok(out)
    }
}

pub(crate) fn collides(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

pub(crate) fn parse_worktree_head(raw: &str) -> Result<Option<&str>> {
    let value = raw.trim();
    if let Some(name) = value.strip_prefix("ref:").map(str::trim) {
        validate_strict_git_ref_name(name)?;
        return Ok(Some(name));
    }
    if !(value.len() == 40 || value.len() == 64) || GitOid::from_hex(value)?.is_zero() {
        bail!("invalid worktree HEAD");
    }
    Ok(None)
}

fn worktree_heads(common: &Path, owner: Option<&Path>) -> Result<Vec<(PathBuf, String)>> {
    let root = common.join("worktrees");
    let mut heads = vec![];
    let entries = match read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(heads),
        Err(e) => return Err(e.into()),
    };
    visit_worktrees(entries, owner, |dir| {
        let path = dir.join("HEAD");
        if !path.symlink_metadata()?.is_file() {
            bail!("invalid worktree registration");
        }
        if let Some(head) = parse_worktree_head(&read_to_string(path)?)? {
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
    use std::fs::{self, create_dir_all, read_to_string};

    #[test]
    fn ensure_fuse_allow_remote_repairs_layr_hook_only_when_unset() {
        let dir = std::env::temp_dir().join(format!("layr-allow-remote-{}", uuid::Uuid::now_v7().simple()));
        create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.worktree");

        // 1. Old Layr worktree config without allowRemote gets repaired.
        fs::write(&cfg, "[core]\n\tfsmonitor = '/usr/bin/layr' --project 'p' git fsmonitor\n\tfsmonitorHookVersion = 2\n")
            .unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        let body = read_to_string(&cfg).unwrap();
        assert!(body.contains("[fsmonitor]\n\tallowRemote = true\n"), "{body}");
        // Idempotent second call.
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(read_to_string(&cfg).unwrap(), body);

        // 2. Explicit allowRemote = false is respected.
        let explicit_false = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor]\n\tallowRemote = false\n";
        fs::write(&cfg, explicit_false).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(read_to_string(&cfg).unwrap(), explicit_false);

        // 3. Inline-section and valueless allowRemote are both respected (fail closed).
        let inline = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor] allowRemote = false\n";
        fs::write(&cfg, inline).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(read_to_string(&cfg).unwrap(), inline);

        let valueless = "[core]\n\tfsmonitor = layr git fsmonitor\n[fsmonitor]\n\tallowRemote\n";
        fs::write(&cfg, valueless).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(read_to_string(&cfg).unwrap(), valueless);

        // 4. Disabled or non-Layr hook is left alone.
        let disabled = "[core]\n\tfsmonitor = false\n";
        fs::write(&cfg, disabled).unwrap();
        ensure_fuse_allow_remote(&dir).unwrap();
        assert_eq!(read_to_string(&cfg).unwrap(), disabled);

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
