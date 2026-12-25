//! One-way publication of a verified shared store. Until verification succeeds
//! every original Git directory is retained, including the mirror being switched.
use crate::{LineRecord, Repo, git, git_remotes, git_store};
use anyhow::{Context, Result, anyhow, bail, ensure};
use layr_objects::{
    GitOid,
    git_pack::{GitPack, GitPackSet},
};
use rusqlite::Connection;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

type Refs = BTreeMap<String, String>;

#[derive(Default, serde::Serialize)]
pub struct Migration {
    pub state: &'static str,
    pub lines: usize,
    pub archived: usize,
    pub refs: Refs,
    pub native_objects: usize,
    pub storage_ids: BTreeMap<String, String>,
    pub backup: Option<PathBuf>,
}

struct Snapshot {
    lines: Vec<LineRecord>,
    active: usize,
    refs: Refs,
}

impl Snapshot {
    fn read(project: &Path, db: &Connection) -> Result<Self> {
        let home = project.parent().and_then(Path::parent).context("invalid project path")?;
        let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(version <= crate::db::CURRENT_SCHEMA_VERSION, "newer schema version {version}, upgrade Layr first");
        let mut stmt = db.prepare(&format!("SELECT {} FROM lines ORDER BY name", Repo::LINE_COLS))?;
        let mut lines = stmt.query_map([], Repo::line_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        for l in &mut lines {
            (l.path, l.is_attached) =
                Repo::resolve_line_path_for(home, project, &l.name, &l.path, l.storage_id.as_deref(), l.is_attached);
        }
        let active = lines.len();
        lines.extend(Repo::read_archive(project, db)?.into_iter().map(|a| a.record));
        let mut stmt = db.prepare("SELECT name, target_oid FROM refs WHERE layer='main'")?;
        let mut refs: Refs = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        refs.retain(|name, _| Repo::mirrorable_ref(name) && git::validate_strict_git_ref_name(name).is_ok());
        for (name, oid) in &refs {
            ensure!(GitOid::from_hex(oid)? != GitOid::ZERO, "invalid SQLite ref {name}={oid}");
        }
        Ok(Self { lines, active, refs })
    }

    fn names(&self) -> BTreeSet<&str> {
        self.lines[..self.active].iter().map(|l| l.name.as_str()).collect()
    }
}

impl Repo {
    pub(crate) fn git_migration_gate(&self) -> Result<fs::File> {
        Self::open_lock_file(&self.project_dir.join("locks/git-migration.lock"))
    }

    pub(crate) fn lock_git_migration_shared(&self) -> Result<fs::File> {
        let gate = self.git_migration_gate()?;
        gate.lock_shared()?;
        Ok(gate)
    }

    /// Inspect all registrations without opening a writable project.
    pub fn git_layout(home: &Path, project: &str) -> Result<&'static str> {
        let (root, mut probe) = Self::open_project_db_readonly(home, project)?;
        let snapshot = Snapshot::read(&root, &*probe.transaction()?)?;
        Ok(if shared(&root, &snapshot)? {
            "shared common.git"
        } else {
            "legacy per-line .git mirrors (run layr sys migrate-git)"
        })
    }

    pub fn migrate_git(home: &Path, project: &str, apply: bool, keep_backup: bool) -> Result<Migration> {
        let home = Self::abs_home_path(home)?;
        let home = home.as_path();
        if !apply {
            let (root, mut probe) = Self::open_project_db_readonly(home, project)?;
            let db = probe.transaction()?;
            let snapshot = Snapshot::read(&root, &db)?;
            if shared(&root, &snapshot)? {
                return Ok(Migration { state: "shared", ..Default::default() });
            }
            return Ok(Inventory::read(home, &root, snapshot, &db, false)?.plan);
        }
        let repo = Self::open(home, project)?;
        let root = &repo.project_dir;
        let snapshot = repo.db.read_snapshot(|db| Snapshot::read(root, db))?;
        // Same order as fork, archive and restore. Hold through verification.
        // No pool writes: the shared barrier excludes GC without an import pin.
        let names = snapshot.names();
        let _locks = names.iter().map(|n| repo.lock_line_workspace(n)).collect::<Result<Vec<_>>>()?;
        let gate = repo.git_migration_gate()?;
        gate.lock()?;
        let _moves = repo.lock_archive_moves()?;
        let barrier = Self::snapshot_barrier(home)?;
        barrier.lock_shared()?;
        let inventory = repo.db.read_snapshot(|db| {
            let locked = Snapshot::read(root, db)?;
            ensure!(locked.names() == names, "active lines changed, rerun migration");
            if shared(root, &locked)? {
                return Ok(None);
            }
            Ok(Some(Inventory::read(home, root, locked, db, true)?))
        })?;
        match inventory {
            Some(inv) => inv.apply(&repo, keep_backup),
            None => Ok(Migration { state: "shared", ..Default::default() }),
        }
    }
}

fn shared(root: &Path, snapshot: &Snapshot) -> Result<bool> {
    absent(&root.join("common.git.migrating"))?;
    let common = root.join("common.git");
    if !common.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        absent(&common)?;
        for entry in fs::read_dir(root)? {
            ensure!(
                !entry?.file_name().to_string_lossy().starts_with("legacy-git-backup-"),
                "incomplete Git migration, inspect legacy-git-backup-* in {}",
                root.display()
            );
        }
        for line in snapshot.lines.iter().filter(|l| l.mount_kind == "native") {
            ensure!(!Path::new(&line.path).join(".git").is_file(), "incomplete Git migration at {}/.git", line.path);
        }
        return Ok(false);
    }
    // A crash between renames must never be reported as a successful retry.
    ensure!(common.join("HEAD").is_file() && common.join("worktrees").is_dir(), "incomplete {}", common.display());
    for line in &snapshot.lines {
        if line.mount_kind != "native" {
            continue;
        }
        let workspace = Path::new(&line.path);
        let wt = common.join("worktrees").join(Repo::registration_id(line)?);
        ensure!(
            workspace.join(".git").symlink_metadata().is_ok_and(|m| m.is_file())
                && wt.join("locked").is_file()
                && crate::resolve_line_git_dir(workspace).is_ok_and(|dir| wt.canonicalize().is_ok_and(|path| dir == path)),
            "incomplete Git migration at {}/.git, inspect legacy-git-backup-* in {}",
            line.path,
            root.display()
        );
    }
    Ok(true)
}

fn absent(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => bail!("unexpected {}, inspect before migration", path.display()),
    }
}

fn plain_dir(path: &Path) -> Result<()> {
    ensure!(
        path.symlink_metadata().with_context(|| path.display().to_string())?.is_dir(),
        "expected a plain directory at {}",
        path.display()
    );
    Ok(())
}

// Record file content, not just mtime. Native Git does not take Layr locks.
type Files = BTreeMap<PathBuf, blake3::Hash>;

fn files(dir: &Path, legacy: bool) -> Result<Files> {
    plain_dir(dir)?;
    let mut result = Files::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(parent) = stack.pop() {
        for entry in fs::read_dir(&parent)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(dir)?;
            let kind = entry.file_type()?;
            ensure!(kind.is_dir() || kind.is_file(), "symlink or special file {}", path.display());
            ensure!(
                entry.file_name() != "gc.pid" && !entry.file_name().to_string_lossy().ends_with(".lock"),
                "active Git lock {}",
                path.display()
            );
            ensure!(
                !legacy
                    || rel != Path::new("info/grafts")
                        && !matches!(
                            rel.to_str(),
                            Some("worktrees" | "commondir" | "gitdir" | "modules" | "shallow" | "reftable")
                        ),
                "unsupported Git metadata {}, resolve it before migration",
                path.display()
            );
            if kind.is_dir() {
                stack.push(path);
            } else {
                let mut hash = blake3::Hasher::new();
                hash.update_reader(fs::File::open(&path)?)?;
                result.insert(rel.to_path_buf(), hash.finalize());
            }
        }
    }
    Ok(result)
}

fn git_path(path: &Path) -> Result<String> {
    Ok(path.to_str().context("non UTF-8 ref")?.replace(std::path::MAIN_SEPARATOR, "/"))
}

struct Mirror {
    line: LineRecord,
    dir: PathBuf,
    files: Files,
    head: String,
    refs: Refs,
}

fn private(name: &str) -> bool {
    ["refs/worktree/", "refs/bisect/", "refs/rewritten/"].iter().any(|prefix| name.starts_with(prefix))
}

fn target(raw: &str) -> Result<String> {
    let value = raw.trim();
    if let Some(name) = git_store::parse_worktree_head(value)? {
        Ok(format!("ref: {name}"))
    } else {
        Ok(GitOid::from_hex(value)?.to_hex())
    }
}

impl Mirror {
    fn read(line: LineRecord, objects: &mut BTreeSet<GitOid>, stores: &[PathBuf; 2], home: &Path) -> Result<Self> {
        Repo::validate_line_name(&line.name)?;
        ensure!(line.mount_kind == "native", "{} uses {} storage, migrate only native lines", line.name, line.mount_kind);
        ensure!(!line.pending_workspace_op, "{} has a pending workspace operation, run layr status first", line.name);
        Repo::registration_id(&line)?;
        let root = Path::new(&line.path);
        ensure!(root.is_absolute() && !line.path.contains(['\n', '\r']), "invalid workspace path");
        plain_dir(root.parent().context("invalid workspace")?)?;
        plain_dir(root)?;
        let dir = root.join(".git");
        let files = files(&dir, true)?;
        for required in ["HEAD", "config"] {
            ensure!(files.contains_key(Path::new(required)), "missing {}", dir.join(required).display());
        }
        plain_dir(&dir.join("objects"))?;
        plain_dir(&dir.join("refs"))?;
        if files.contains_key(Path::new("objects/info/alternates")) {
            for raw in fs::read_to_string(dir.join("objects/info/alternates"))?.lines().filter(|s| !s.is_empty()) {
                let alt = Path::new(raw);
                let known = stores.iter().any(|store| {
                    alt == store || alt.canonicalize().ok().zip(store.canonicalize().ok()).is_some_and(|(a, b)| a == b)
                });
                // After a home move only missing Layr paths may be rebound.
                let packs = stores[1].strip_prefix(home)?;
                ensure!(
                    alt.is_absolute()
                        && (known || (!alt.try_exists()? && (alt.ends_with("objects/git") || alt.ends_with(packs)))),
                    "unsupported Git alternate {raw}"
                );
            }
        }
        let head = target(&fs::read_to_string(dir.join("HEAD"))?).context("invalid HEAD")?;
        let mut refs = Refs::new();
        if files.contains_key(Path::new("packed-refs")) {
            for raw in fs::read_to_string(dir.join("packed-refs"))?.lines() {
                if raw.starts_with(['#', '^']) {
                    continue;
                }
                let (oid, name) = raw.split_once(' ').context("malformed packed-refs")?;
                git::validate_strict_git_ref_name(name)?;
                ensure!(refs.insert(name.to_owned(), target(oid)?).is_none(), "duplicate packed ref {name}");
            }
        }
        for rel in files.keys() {
            if rel.starts_with("refs") {
                let name = git_path(rel)?;
                git::validate_strict_git_ref_name(&name)?;
                refs.insert(name.to_owned(), target(&fs::read_to_string(dir.join(rel))?).with_context(|| name.to_owned())?);
            } else if rel.starts_with("objects/pack") {
                if rel.extension().is_some_and(|ext| ext == "idx") {
                    objects.extend(GitPack::open(&dir.join(rel))?.oids());
                } else if rel.extension().is_some_and(|ext| ext == "pack") {
                    ensure!(files.contains_key(&rel.with_extension("idx")), "missing pack index for {}", rel.display());
                }
            } else if let Ok(p) = rel.strip_prefix("objects")
                && let Some((bucket, rest)) = p.to_str().and_then(|s| s.split_once(std::path::MAIN_SEPARATOR))
                && bucket.len() == 2
                && rest.len() == 38
            {
                objects.insert(GitOid::from_hex(&format!("{bucket}{rest}"))?);
            }
        }
        collision_check(refs.keys().filter(|n| private(n)))?;
        if let Some(branch) = head.strip_prefix("ref: ") {
            ensure!(refs.contains_key(branch) || !line.layer_heads.contains_key("main"), "HEAD points to missing {branch}");
        }
        Ok(Self { line, dir, files, head, refs })
    }

    fn id(&self) -> &str {
        self.line.storage_key()
    }
    fn backup(&self, backup: &Path) -> PathBuf {
        backup.join(format!("{}.git", self.id()))
    }
}

struct Inventory {
    mirrors: Vec<Mirror>,
    recorded: Refs,
    stores: [PathBuf; 2],
    remotes: BTreeMap<String, String>,
    plan: Migration,
}

fn git_at(dir: &Path) -> Command {
    let mut cmd = git::clean_git_in(dir);
    cmd.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0", "-c", "maintenance.auto=0"]);
    cmd
}

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("{cmd:?}"))?;
    ensure!(out.status.success(), "{cmd:?}: {} {}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    Ok(out.stdout)
}

fn collision_check<'a>(names: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut seen = BTreeMap::new();
    for name in names {
        let key = name.to_lowercase();
        if let Some(other) = seen.insert(key, name) {
            ensure!(other == name, "Git ref collision: {name} and {other}");
        }
    }
    for (key, name) in &seen {
        for (i, _) in key.match_indices('/') {
            if let Some(parent) = seen.get(&key[..i]) {
                bail!("Git ref collision: {name} and {parent}");
            }
        }
    }
    Ok(())
}

impl Inventory {
    fn read(home: &Path, root: &Path, snapshot: Snapshot, db: &Connection, apply: bool) -> Result<Self> {
        let stores = [home.join("objects/git"), root.join("git-packs")];
        let mut storage_ids = BTreeMap::new();
        let mut objects = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut heads = BTreeMap::new();
        let mut mirrors = Vec::new();
        let mut errors = Vec::new();
        for mut line in snapshot.lines {
            if line.storage_id.is_none() {
                let id = if apply { Repo::new_line_storage_id() } else { format!("-preview-{}", mirrors.len()) };
                storage_ids.insert(line.name.clone(), id.clone());
                line.storage_id = Some(id);
            }
            let label = format!("{} ({}/.git)", line.name, line.path);
            match Mirror::read(line, &mut objects, &stores, home) {
                Ok(m) => {
                    ensure!(
                        crate::repo::same_fs_dev(&m.dir, &root.canonicalize()?),
                        "cannot rename {} across filesystems",
                        m.dir.display()
                    );
                    ensure!(ids.insert(m.id().to_lowercase()), "duplicate storage id {}", m.id());
                    if let Some(branch) = m.head.strip_prefix("ref: ")
                        && let Some(other) = heads.insert(branch.to_owned(), m.line.name.clone())
                    {
                        bail!("{} and {other} both check out {branch}", m.line.name);
                    }
                    mirrors.push(m);
                }
                Err(e) => errors.push(format!("{label}: {e:#}")),
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("\n"));
        let mut native_objects = 0;
        let packs = stores.iter().map(|s| GitPackSet::new(s.join("pack"))).collect::<Vec<_>>();
        'object: for oid in objects {
            for (store, pack) in stores.iter().zip(&packs) {
                if store.join(oid.bucket()).join(&oid.to_hex()[2..]).try_exists()? || pack.contains(&oid)? {
                    continue 'object;
                }
            }
            native_objects += 1;
        }
        let mut inv = Self {
            plan: Migration {
                state: "plan",
                lines: mirrors.len(),
                archived: mirrors.len() - snapshot.active,
                native_objects,
                storage_ids,
                ..Default::default()
            },
            mirrors,
            recorded: snapshot.refs,
            stores,
            remotes: BTreeMap::new(),
        };
        let mirror_refs: BTreeSet<String> = inv.mirrors.iter().flat_map(|m| m.refs.keys()).filter(|n| !private(n)).cloned().collect();
        let ref_collides = |a: &str, b: &str| {
            let (a, b) = (a.to_lowercase(), b.to_lowercase());
            a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
        };
        let mut names = mirror_refs.clone();
        for (name, sql) in &inv.recorded {
            if private(name) || names.contains(name) { continue; }
            // A namespace-detached line stores its head in `HEAD` + `layr-detached`; skip its
            // SQLite-only `refs/heads/<line>` when a mirror ref blocks that namespace and `HEAD`
            // already contains the SQLite commit.
            let detached_owner = inv.mirrors.iter().find(|m| {
                !m.head.starts_with("ref: ") && Repo::line_attached_ref(&m.line) == *name
            });
            if let Some(owner) = detached_owner
                && mirror_refs.iter().any(|r| ref_collides(name, r))
                && (owner.head == *sql || inv.ancestor(sql, &owner.head)?)
            {
                continue;
            }
            names.insert(name.clone());
        }
        collision_check(names.iter().chain(heads.keys()))?;
        for name in names {
            match inv.resolve(&name, db) {
                Ok(value) => {
                    inv.plan.refs.insert(name, value);
                }
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("\n"));
        for m in &inv.mirrors {
            if let Some(branch) = m.head.strip_prefix("ref: ") {
                ensure!(
                    m.refs.get(branch) == inv.plan.refs.get(branch),
                    "{}: migration would move HEAD on {branch}",
                    m.line.name
                );
            }
        }
        let mut tips = BTreeSet::new();
        for m in &inv.mirrors {
            for value in m.refs.values().chain([&m.head]) {
                if !value.starts_with("ref: ") {
                    tips.insert(GitOid::from_hex(value)?);
                }
            }
        }
        for (name, value) in &inv.plan.refs {
            let mut resolved = value;
            let mut seen = BTreeSet::new();
            while let Some(next) = resolved.strip_prefix("ref: ") {
                ensure!(seen.insert(next), "symbolic ref cycle at {name}");
                resolved = inv.plan.refs.get(next).with_context(|| format!("dangling symbolic ref {name} -> {next}"))?;
            }
            tips.insert(GitOid::from_hex(resolved)?);
        }
        if !tips.is_empty() {
            verify_objects(inv.combined_git()?, &tips, false)?;
        }
        Ok(inv)
    }

    fn combined_git(&self) -> Result<Command> {
        let mut cmd = git_at(&self.mirrors.first().context("missing Git mirror")?.dir);
        // Git accepts C-quoted entries. A line name like fix:login can
        // itself contain the platform path-list separator.
        let separator = if cfg!(windows) { ";" } else { ":" };
        let mut paths = Vec::new();
        for path in
            self.mirrors.iter().skip(1).map(|m| m.dir.join("objects")).chain(self.stores.iter().filter(|p| p.is_dir()).cloned())
        {
            let raw = path.to_str().context("non UTF-8 Git alternate")?;
            paths.push(if raw.contains(separator) {
                format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                raw.to_owned()
            });
        }
        cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", paths.join(separator));
        Ok(cmd)
    }

    fn ancestor(&self, a: &str, b: &str) -> Result<bool> {
        if a == b {
            return Ok(true);
        }
        if a.starts_with("ref:") || b.starts_with("ref:") {
            return Ok(false);
        }
        let out = self.combined_git()?.args(["merge-base", "--is-ancestor", a, b]).output()?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!("cannot establish ancestry: {}", String::from_utf8_lossy(&out.stderr)),
        }
    }

    fn resolve(&self, name: &str, db: &Connection) -> Result<String> {
        let sources: Vec<_> = self.mirrors.iter().filter_map(|m| Some((m, m.refs.get(name)?))).collect();
        let sql = self.recorded.get(name);
        let Some(&(first, initial)) = sources.first() else {
            return target(sql.context("missing ref")?);
        };
        let conflict = || {
            format!(
                "ambiguous {name}: {}",
                sources
                    .iter()
                    .map(|(m, v)| format!("{}={v}", m.line.name))
                    .chain(sql.map(|v| format!("SQLite={v}")))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        if name == "refs/stash" {
            let log = Path::new("logs/refs/stash");
            ensure!(
                sql.is_none_or(|v| v == initial)
                    && sources.iter().all(|(m, v)| *v == initial && m.files.get(log) == first.files.get(log)),
                "{}. Convert one stash to a branch or pop it first",
                conflict()
            );
            return Ok(initial.clone());
        }
        if !name.starts_with("refs/heads/") && !name.starts_with("refs/remotes/") {
            ensure!(sources.iter().all(|(_, v)| *v == initial) && sql.is_none_or(|v| v == initial), "{}", conflict());
            return Ok(initial.clone());
        }
        if let Some((owner, tip)) = sources.iter().find(|(m, _)| name.strip_prefix("refs/heads/") == Some(&m.line.name)) {
            let mut history = None;
            let tips: BTreeSet<_> = sources.iter().map(|(_, v)| *v).chain(sql).collect();
            for other in tips {
                if self.ancestor(other, tip).with_context(conflict)? {
                    continue;
                }
                // An amend can leave a sibling on a former, non-ancestor tip.
                // Require evidence for this branch and this generation of the
                // owning line. Mere membership in the object pool proves neither.
                let mut generation = owner.line.clone();
                if self.plan.storage_ids.contains_key(&generation.name) {
                    generation.storage_id = None;
                }
                let current = generation.layer_heads.get("main").context("missing owner head").with_context(conflict)?;
                ensure!(
                    self.ancestor(current, tip).with_context(conflict)? && !self.ancestor(tip, other).with_context(conflict)?,
                    "{}",
                    conflict()
                );
                if history.is_none() {
                    history = Some(Repo::line_written_ref_oids_tx(db, &generation, name)?);
                }
                ensure!(history.as_ref().is_some_and(|h| h.contains(other) && other != current), "{}", conflict());
            }
            return Ok((*tip).clone());
        }
        // Compare every distinct pair. Two independent tips remain a conflict
        // even if a third mirror holds a merge of both.
        let mut tips = BTreeSet::new();
        tips.extend(sources.iter().map(|(_, v)| *v));
        tips.extend(sql);
        if tips.len() == 1 {
            return Ok(initial.clone());
        }
        let mut winner = initial;
        for (i, a) in tips.iter().enumerate() {
            for b in tips.iter().take(i) {
                if self.ancestor(a, b).with_context(conflict)? == self.ancestor(b, a).with_context(conflict)? {
                    bail!("{}", conflict());
                }
            }
            if self.ancestor(winner, a).with_context(conflict)? {
                winner = a;
            }
        }
        Ok(winner.clone())
    }
}

fn copy(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst.parent().context("missing parent")?)?;
    fs::copy(src, dst).with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
    Ok(())
}

fn write_ref(dir: &Path, name: &str, value: &str) -> Result<()> {
    git::validate_strict_git_ref_name(name)?;
    let path = dir.join(name);
    fs::create_dir_all(path.parent().context("missing ref parent")?)?;
    writeln!(fs::File::create_new(&path).with_context(|| path.display().to_string())?, "{value}")?;
    Ok(())
}

fn needs_hooks_path(wt: &Path) -> Result<bool> {
    // git_at disables hooks on the command line, so query the real config here.
    let out = git::clean_git_in(wt).args(["config", "--get", "core.hooksPath"]).output()?;
    match out.status.code() {
        Some(0) => return Ok(false),
        Some(1) => (),
        _ => bail!("read core.hooksPath: {}", String::from_utf8_lossy(&out.stderr)),
    }
    for entry in fs::read_dir(wt.join("hooks"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() && !entry.file_name().to_string_lossy().ends_with(".sample") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn clean_worktree_config(wt: &Path, config: &Path, remotes: &BTreeMap<String, String>) -> Result<()> {
    let edit = || {
        let mut cmd = git_at(wt);
        cmd.args(["config", "--file"]).arg(config);
        cmd
    };
    // Ask Git to parse quoting, key case and whitespace. Remove only generated
    // values, retaining user settings even in the same remote section.
    let raw = run(edit().args(["--null", "--list"]))?;
    let entries: Vec<_> =
        std::str::from_utf8(&raw)?.split_terminator('\0').map(|pair| pair.split_once('\n').unwrap_or((pair, ""))).collect();
    let mut remove = BTreeSet::new();
    let mut managed = BTreeSet::new();
    for &(key, value) in &entries {
        if let Some(name) = key.strip_prefix("remote.").and_then(|k| k.strip_suffix(".pushurl"))
            && value == git_remotes::PUSH_DISABLED_URL
        {
            managed.insert(name);
        }
    }
    for &(key, value) in &entries {
        if key == "core.worktree" || (key.starts_with("extensions.") && !matches!(key, "extensions.worktreeconfig" | "extensions.noop")) {
            bail!("unsupported Git config key {key} in {}", config.display());
        }
        if matches!(key, "core.repositoryformatversion" | "extensions.worktreeconfig" | "extensions.noop") {
            remove.insert((key, value));
        }
        let Some((name, field)) = key.strip_prefix("remote.").and_then(|k| k.rsplit_once('.')) else { continue };
        let managed = managed.contains(name);
        let current = remotes.get(name);
        let generated = match field {
            "pushurl" => value == git_remotes::PUSH_DISABLED_URL,
            "url" => {
                if managed && entries.iter().filter(|(k, _)| *k == key).any(|(_, v)| *v != value) {
                    bail!("ambiguous URLs for Layr remote {name}, reconcile before migration");
                }
                managed || current.is_some_and(|url| url == value)
            }
            "fetch" => (managed || current.is_some()) && value == format!("+refs/heads/*:refs/remotes/{name}/*"),
            _ => false,
        };
        if generated {
            remove.insert((key, value));
        }
    }
    for (key, value) in remove {
        run(edit().args(["--fixed-value", "--unset-all", key, value]))?;
    }
    run(edit().args(["--replace-all", "core.bare", "false"]))?;
    Ok(())
}

impl Mirror {
    fn stage(&self, repo: &Repo, stage: &Path, remotes: &BTreeMap<String, String>, plan_refs: &Refs) -> Result<()> {
        let wt = stage.join("worktrees").join(self.id());
        let final_dir = repo.project_dir.canonicalize()?.join("common.git/worktrees").join(self.id());
        fs::create_dir(&wt)?;
        for rel in self.files.keys() {
            let src = self.dir.join(rel);
            if rel.starts_with("objects") {
                // Commit graphs and multi-pack indexes describe only the old store.
                if rel.starts_with("objects/info")
                    || rel.starts_with("objects/pack/multi-pack-index.d")
                    || rel.starts_with("objects/pack/multi-pack-index")
                {
                    continue;
                }
                let dst = stage.join(rel);
                if !dst.try_exists()? {
                    copy(&src, &dst)?;
                }
            } else if rel.starts_with("logs/refs") {
                let name = git_path(rel.strip_prefix("logs")?)?;
                if private(&name) {
                    copy(&src, &wt.join(rel))?;
                } else {
                    copy(&src, &wt.join("layr-legacy").join(rel))?;
                }
            } else if !rel.starts_with("refs") && !matches!(rel.to_str(), Some("config" | "config.worktree" | "packed-refs")) {
                copy(&src, &wt.join(rel))?;
            }
        }
        for (name, value) in &self.refs {
            if private(name) {
                write_ref(&wt, name, value)?;
            }
        }
        let branch = Repo::line_attached_ref(&self.line);
        let branch_lc = branch.to_lowercase();
        let ref_conflict = !self.head.starts_with("ref: ")
            && plan_refs.keys().chain(self.refs.keys()).any(|r| {
                let r = r.to_lowercase();
                r.starts_with(&format!("{branch_lc}/")) || branch_lc.starts_with(&format!("{r}/"))
            });
        if git::is_expected_detached_branch(&self.dir, &branch) || ref_conflict {
            fs::write(wt.join("layr-detached"), branch)?;
        }
        fs::write(wt.join("commondir"), "../..\n")?;
        fs::write(wt.join("locked"), "layr-managed worktree\n")?;
        fs::write(wt.join("gitdir"), format!("{}\n", self.dir.display()))?;
        let mut cfg = fs::read_to_string(self.dir.join("config"))?;
        if self.files.contains_key(Path::new("config.worktree")) {
            cfg.push('\n');
            cfg.push_str(&fs::read_to_string(self.dir.join("config.worktree"))?);
        }
        let config = wt.join("config.worktree");
        fs::write(&config, cfg)?;
        clean_worktree_config(&wt, &config, remotes)?;
        let exclude = wt.join("info/exclude");
        if exclude.is_file() {
            let final_path = final_dir.join("info/exclude");
            let mut rules = git_remotes::inherited_excludes(&wt, &final_path)?;
            if !rules.is_empty() {
                rules.extend(fs::read(&exclude)?);
                fs::write(exclude, rules)?;
            }
            run(git_at(&wt).args(["config", "--file"]).arg(&config).args(["--add", "core.excludesFile"]).arg(final_path))?;
        }
        if wt.join("hooks").is_dir() && needs_hooks_path(&wt)? {
            run(git_at(&wt)
                .args(["config", "--file"])
                .arg(&config)
                .args(["--add", "core.hooksPath"])
                .arg(final_dir.join("hooks")))?;
        }
        Ok(())
    }

    fn gitfile(&self, common: &Path) -> String {
        let dir = if self.line.is_attached { common.join("worktrees") } else { PathBuf::from("../../common.git/worktrees") };
        format!("gitdir: {}\n", dir.join(self.id()).display())
    }

    fn unchanged(&self, dir: &Path) -> Result<()> {
        let current = files(dir, true)?;
        if let Some(rel) = current.keys().chain(self.files.keys()).find(|p| current.get(*p) != self.files.get(*p)) {
            bail!("native Git changed {} during migration", self.dir.join(rel).display());
        }
        Ok(())
    }
}

impl Inventory {
    fn stage(&self, repo: &Repo, stage: &Path) -> Result<()> {
        git_remotes::sync_git_config_remotes(stage, &self.remotes)?;
        let mut alts = fs::OpenOptions::new().append(true).open(stage.join("objects/info/alternates"))?;
        let packs = repo.git_packs_dir();
        if packs.is_dir() {
            writeln!(alts, "{}", packs.display())?;
        }
        drop(alts);
        for m in &self.mirrors {
            m.stage(repo, stage, &self.remotes, &self.plan.refs).with_context(|| format!("stage {}", m.dir.display()))?;
        }
        for (name, value) in &self.plan.refs {
            write_ref(stage, name, value)?;
            let log = Path::new("logs").join(name);
            // Prefer the branch owner's log. Retain the other histories in
            // each registration, without inventing a combined reflog order.
            let source = self
                .mirrors
                .iter()
                .filter(|m| m.refs.get(name) == Some(value) && m.files.contains_key(&log))
                .max_by_key(|m| name.strip_prefix("refs/heads/") == Some(m.line.name.as_str()));
            if let Some(m) = source {
                copy(&m.dir.join(&log), &stage.join(&log))?;
            }
        }
        self.verify(stage, None)
    }

    fn verify(&self, store: &Path, live: Option<&Repo>) -> Result<()> {
        if let Some(repo) = live {
            ensure!(repo.shared_git(), "shared store was not published");
        }
        run(git_at(store).args(["fsck", "--no-dangling"]))?;
        let raw = run(git_at(store).args(["for-each-ref", "--format=%(refname) %(objectname) %(symref)"]))?;
        let mut actual = Refs::new();
        for row in std::str::from_utf8(&raw)?.lines() {
            let (name, rest) = row.split_once(' ').context("invalid ref output")?;
            let (oid, sym) = rest.split_once(' ').context("invalid ref target")?;
            actual.insert(name.into(), if sym.is_empty() { oid.into() } else { format!("ref: {sym}") });
        }
        ensure!(actual == self.plan.refs, "verification failed: expected {:?}, found {actual:?}", self.plan.refs);
        let mut blobs = BTreeSet::new();
        for (i, m) in self.mirrors.iter().enumerate() {
            let wt = store.join("worktrees").join(m.id());
            let root = Path::new(&m.line.path);
            if let Some(repo) = live {
                ensure!(repo.checked_git_dir(&m.line, root)? == wt, "wrong worktree at {}", root.display());
                if i < self.plan.lines - self.plan.archived {
                    run(git::clean_git_cmd()
                        .current_dir(root)
                        .env("GIT_OPTIONAL_LOCKS", "0")
                        .env("GIT_NO_LAZY_FETCH", "1")
                        .args(["-c", "core.hooksPath=/dev/null", "status", "--porcelain"]))?;
                }
            }
            ensure!(target(&fs::read_to_string(wt.join("HEAD"))?)? == m.head, "HEAD changed for {}", m.line.name);
            if !m.head.strip_prefix("ref: ").is_some_and(|name| !m.refs.contains_key(name)) {
                run(git_at(&wt).args(["rev-parse", "--verify", "HEAD^{commit}"]))?;
            }
            for (name, value) in &m.refs {
                if private(name) {
                    ensure!(target(&fs::read_to_string(wt.join(name))?)? == *value, "changed private ref {name}");
                    run(git_at(&wt).args(["rev-parse", "--verify", &format!("{name}^{{object}}")]))?;
                }
            }
            let raw = run(git_at(&wt).arg("--work-tree").arg(root).args(["ls-files", "--stage", "-z"]))?;
            for entry in raw.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let mut fields = entry.split(|b| *b == b' ');
                if fields.next() == Some(b"160000") {
                    continue;
                } // gitlink to a different repository
                blobs.insert(GitOid::from_hex(std::str::from_utf8(fields.next().context("invalid index entry")?)?)?);
            }
        }
        verify_objects(git_at(store), &blobs, true)
    }

    fn apply(mut self, repo: &Repo, keep: bool) -> Result<Migration> {
        let stage = repo.project_dir.join("common.git.migrating");
        let backup = repo.project_dir.join(format!("legacy-git-backup-{}-{}", crate::now_unix(), uuid::Uuid::now_v7()));
        self.remotes = repo.line_git_remotes()?;
        fs::create_dir(&stage)?;
        let result = (|| {
            repo.init_git_store_at(&stage)?;
            self.stage(repo, &stage)?;
            for m in &self.mirrors {
                m.unchanged(&m.dir)?;
            }
            self.assign_ids(repo)?;
            self.check_snapshot(repo)?;
            self.publish(repo, &stage, &backup)
        })();
        if let Err(e) = result {
            if stage.is_dir() {
                crate::repo_gc::remove_git_tree(&stage).with_context(|| format!("{e:#}, cleanup {}", stage.display()))?;
            }
            return Err(e);
        }
        if keep {
            self.plan.backup = Some(backup);
        } else {
            crate::repo_gc::remove_git_tree(&backup)
                .with_context(|| format!("migration verified, cannot remove backup {}", backup.display()))?;
        }
        self.plan.state = "migrated";
        Ok(self.plan)
    }

    // Assign once, before any gitfile can point at an ID. The IDs are valid
    // legacy identities too, so a crash or rollback can reuse them on retry.
    fn assign_ids(&self, repo: &Repo) -> Result<()> {
        if self.plan.storage_ids.is_empty() {
            return Ok(());
        }
        repo.db.write(|tx| {
            for (i, m) in self.mirrors.iter().enumerate() {
                let line = &m.line;
                let Some(id) = self.plan.storage_ids.get(&line.name) else { continue };
                let n = if i < self.plan.lines - self.plan.archived {
                    tx.execute("UPDATE lines SET storage_id=?1, is_attached=?2 WHERE name=?3 AND storage_id IS NULL AND created_at=?4",
                        rusqlite::params![id, line.is_attached, line.name, line.created_at])?
                } else {
                    tx.execute("UPDATE archived_lines SET row_json=json_set(row_json,'$.storage_id',?1)
                        WHERE name=?2 AND json_extract(row_json,'$.storage_id') IS NULL AND json_extract(row_json,'$.created_at')=?3",
                        rusqlite::params![id, line.name, line.created_at])?
                };
                ensure!(n == 1, "line {} changed during migration", line.name);
            }
            Ok(())
        })
    }

    fn check_snapshot(&self, repo: &Repo) -> Result<()> {
        let current = repo.db.read_snapshot(|db| Snapshot::read(&repo.project_dir, db))?;
        ensure!(
            repo.line_git_remotes()? == self.remotes
                && current.refs == self.recorded
                && current.active == self.plan.lines - self.plan.archived
                && current.lines.len() == self.mirrors.len()
                && current.lines.iter().zip(&self.mirrors).all(|(line, m)| {
                    line.name == m.line.name
                        && line.path == m.line.path
                        && line.storage_id == m.line.storage_id
                        && line.is_attached == m.line.is_attached
                        && line.mount_kind == "native"
                        && !line.pending_workspace_op
                        && line.layer_heads == m.line.layer_heads
                }),
            "project metadata changed, rerun migration"
        );
        Ok(())
    }

    fn publish(&self, repo: &Repo, stage: &Path, backup: &Path) -> Result<()> {
        let common = repo.common_git();
        let staged = files(stage, false)?;
        absent(&common)?;
        fs::create_dir(backup)?;
        let mut published = false;
        let prepared = backup.join("gitfile");
        let mut moved = 0;
        let mut linked = 0;
        let result = (|| -> Result<()> {
            for m in &self.mirrors {
                let mut file = fs::File::create_new(&prepared)?;
                file.write_all(m.gitfile(&common).as_bytes())?;
                file.sync_all()?;
                let original = m.backup(backup);
                fs::rename(&m.dir, &original).with_context(|| format!("back up {}", m.dir.display()))?;
                moved += 1;
                // Publish complete bytes without overwriting a raced .git.
                fs::hard_link(&prepared, &m.dir).with_context(|| format!("install gitfile {}", m.dir.display()))?;
                linked += 1;
                fs::remove_file(&prepared)?;
            }
            fs::rename(stage, &common).with_context(|| format!("publish {}", common.display()))?;
            published = true;
            self.verify(&common, Some(repo))?;
            self.check_snapshot(repo)?;
            for m in &self.mirrors {
                m.unchanged(&m.backup(backup))?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            let retired = backup.join("common.git");
            if published {
                fs::rename(&common, &retired).with_context(|| format!("{e:#}, cannot roll back {}", common.display()))?;
            }
            let mut failed = Vec::new();
            for (i, m) in self.mirrors[..moved].iter().enumerate().rev() {
                let restore = (|| -> Result<()> {
                    if i < linked {
                        ensure!(
                            m.dir.symlink_metadata()?.is_file() && fs::read_to_string(&m.dir)? == m.gitfile(&common),
                            "unexpected replacement gitfile"
                        );
                        fs::remove_file(&m.dir)?;
                    }
                    absent(&m.dir)?;
                    fs::rename(m.backup(backup), &m.dir)?;
                    Ok(())
                })();
                if let Err(err) = restore {
                    failed.push(format!("{}: {err:#}", m.dir.display()));
                }
            }
            ensure!(failed.is_empty(), "{e:#}, incomplete rollback, originals at {}: {}", backup.display(), failed.join(", "));
            // Never discard native writes made during post-switch checks.
            if published {
                ensure!(
                    files(&retired, false).is_ok_and(|current| current == staged),
                    "{e:#}, migration rolled back, changed shared store preserved in {}",
                    retired.display()
                );
                fs::rename(&retired, stage).with_context(|| format!("{e:#}, cleanup {}", retired.display()))?;
            }
            if prepared.try_exists()? {
                fs::remove_file(prepared)?;
            }
            fs::remove_dir(backup).with_context(|| format!("{e:#}, cleanup {}", backup.display()))?;
            return Err(e.context("migration rolled back"));
        }
        Ok(())
    }
}

fn verify_objects(mut cmd: Command, objects: &BTreeSet<GitOid>, index: bool) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let mut child = cmd
        .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("missing cat-file stdin")?;
    let output = std::thread::scope(|s| -> Result<_> {
        let writer = s.spawn(move || -> std::io::Result<()> {
            for oid in objects {
                writeln!(input, "{oid}")?;
            }
            Ok(())
        });
        let result = child.wait_with_output()?;
        writer.join().map_err(|_| anyhow!("cat-file input thread failed"))??;
        Ok(result)
    })?;
    ensure!(output.status.success(), "cat-file: {}", String::from_utf8_lossy(&output.stderr));
    let mut lines = std::str::from_utf8(&output.stdout)?.lines();
    for oid in objects {
        let (actual, kind) = lines.next().and_then(|s| s.split_once(' ')).context("incomplete cat-file response")?;
        ensure!(actual == oid.to_hex() && kind != "missing", "missing Git object {oid}");
        ensure!(!index || kind == "blob", "missing index blob {oid}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_readonly_migration_trees() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-cleanup-{}", uuid::Uuid::now_v7()));
        for name in ["legacy-git-backup-test", "common.git.migrating"] {
            let tree = root.join(name);
            let dir = tree.join("objects/pack");
            fs::create_dir_all(&dir)?;
            let file = dir.join("test.pack");
            fs::write(&file, "pack")?;
            for path in [&file, &dir] {
                let mut perms = path.metadata()?.permissions();
                perms.set_readonly(true);
                fs::set_permissions(path, perms)?;
            }
            crate::repo_gc::remove_git_tree(&tree)?;
            assert!(!tree.exists());
        }
        Ok(fs::remove_dir(root)?)
    }

    #[test]
    fn checks_all_path_prefixes_even_with_intervening_names() {
        let names = ["refs/heads/A", "refs/heads/a-b", "refs/heads/a/b/c"].map(String::from);
        assert!(collision_check(names.iter()).is_err());
        assert!(collision_check(names[..2].iter()).is_ok());
    }

    #[test]
    fn strict_ref_targets_preserve_symbolic_refs() {
        assert_eq!(target("ref: refs/remotes/origin/main\n").unwrap(), "ref: refs/remotes/origin/main");
        for bad in ["ref: ../outside", "ref: refs/heads/a.lock", "ref: refs/heads/../oops", &"0".repeat(40)] {
            assert!(target(bad).is_err(), "{bad}");
        }
    }
}
