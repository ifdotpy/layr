use anyhow::{Context, Result, bail};
use layr_core::{GlobalConfig, LineRecord, MAIN_LAYER, ProjectDb, Repo, layr_home, layr_home_env};
use layr_objects::fsutil::LstatExt;
use serde::Serialize;
#[cfg(unix)]
use std::fs::metadata;
use std::{
    env,
    fs::{self, canonicalize, read_dir},
    path::{Component, Path, PathBuf},
};

pub const GIB: u64 = 1024 * 1024 * 1024;

/// Format helper: convert a byte count to MiB.
pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Format helper: convert a byte count to GiB.
pub fn gib(bytes: u64) -> f64 {
    mib(bytes) / 1024.0
}

pub(crate) fn canon_or(p: &Path) -> PathBuf {
    canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

pub(crate) fn open_lock_file(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)
}

pub(crate) fn clip_chars(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// The first `max` names, then the number left out: `a, b, c, +4 more`.
pub fn preview<S: AsRef<str>>(names: &[S], max: usize) -> String {
    let shown: Vec<_> = names.iter().take(max).map(AsRef::as_ref).collect();
    let more = names.len() - shown.len();
    if more > 0 { format!("{}, +{more} more", shown.join(", ")) } else { shown.join(", ") }
}

/// Resolved CLI context: `~/.layr` home, active project name, active line name, and cwd.
#[derive(Clone, Debug, Default)]
pub struct CliCtx {
    pub home: PathBuf,
    pub project: Option<String>,
    pub line: Option<String>,
    /// Explicitly supplied `--project` flag or `LAYR_PROJECT` env (not cwd-inferred).
    pub explicit_project: Option<String>,
    /// Explicitly supplied `--line` flag or `LAYR_LINE` env (not cwd-inferred).
    pub explicit_line: Option<String>,
    pub json: bool,
    pub cwd: PathBuf,
}

impl CliCtx {
    pub fn resolve(
        home_flag: Option<PathBuf>,
        project_flag: Option<String>,
        line_flag: Option<String>,
        json: bool,
    ) -> Result<Self> {
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::resolve_at(home_flag, project_flag, line_flag, json, cwd)
    }

    pub(crate) fn discover_from_cwd(&mut self, allow_infer: bool) -> Result<()> {
        let default_hit =
            (self.project.is_none() || self.line.is_none()).then(|| detect_from_cwd(&self.home, &self.cwd)).flatten();
        let mut found = default_hit.clone().filter(|(p, _)| self.project.as_ref().is_none_or(|cur| cur == p));
        let explicit_in_home = self.explicit_project.as_deref().is_some_and(|p| {
            Repo::validate_open_project_name(p).is_ok()
                && ProjectDb::probe_layr_project_db(&self.home.join("projects").join(p).join("meta.sqlite")) != Some(false)
        });
        if found.is_none() && default_hit.is_none() && !explicit_in_home {
            if self.explicit_project.is_none() {
                let canon_cwd = canon_or(&self.cwd);
                if let Some(name) = project_folder_holding(&self.home, &canon_cwd)
                    && ProjectDb::probe_layr_project_db(&self.home.join("projects").join(&name).join("meta.sqlite")).is_none()
                {
                    Repo::open_project_db_readonly(&self.home, &name)?;
                }
            }
            if allow_infer
                && let Some((home, proj, line)) = infer_home_from_cwd(&self.home, &self.cwd, self.explicit_project.as_deref())?
            {
                self.home = home;
                found = Some((proj, line));
            }
        }
        if let Some((project, line)) = found.or_else(|| self.project.is_none().then(|| detect_from_marker(&self.cwd)).flatten()) {
            self.project = Some(project);
            if self.line.is_none() {
                self.line = line;
            }
        }
        Ok(())
    }

    pub fn resolve_at(
        home_flag: Option<PathBuf>,
        project_flag: Option<String>,
        line_flag: Option<String>,
        json: bool,
        cwd: PathBuf,
    ) -> Result<Self> {
        let allow_infer = home_flag.is_none() && layr_home_env().is_none();
        let mut ctx = Self::explicit(home_flag, project_flag, line_flag, json, cwd)?;
        ctx.discover_from_cwd(allow_infer)?;
        Ok(ctx)
    }

    /// Home-wide diagnostics must not discover or open workspaces.
    pub fn explicit(
        home: Option<PathBuf>,
        project: Option<String>,
        line: Option<String>,
        json: bool,
        cwd: PathBuf,
    ) -> Result<Self> {
        let home = Repo::abs_path_at(&cwd, &home.unwrap_or_else(layr_home))?;
        let project = project.or_else(|| env::var("LAYR_PROJECT").ok());
        let line = line.or_else(|| env::var("LAYR_LINE").ok());
        Ok(Self { home, explicit_project: project.clone(), explicit_line: line.clone(), project, line, json, cwd })
    }

    /// Resolve a request-scoped context for an optional `cwd` override (used by `layr mcp serve`).
    /// Relative paths resolve against `self.cwd`; non-directory paths fail fast.
    pub fn for_cwd(&self, cwd_override: Option<&str>, json: bool) -> Result<Self> {
        if let Some(raw) = cwd_override.filter(|s| !s.trim().is_empty()) {
            let resolved = self.resolve_cwd_path(Path::new(raw));
            if !resolved.is_dir() {
                bail!("requested cwd '{}' is not an existing directory", resolved.display());
            }
            // Explicit `cwd` must discover project & line solely from `resolved`, never from server `-l` or `LAYR_PROJECT`/`LAYR_LINE`.
            let mut ctx = Self { home: self.home.clone(), json, cwd: resolved, ..Default::default() };
            ctx.discover_from_cwd(false)?;
            return Ok(ctx);
        }
        Self::resolve_at(
            Some(self.home.clone()),
            self.explicit_project.clone(),
            self.explicit_line.clone(),
            json,
            self.cwd.clone(),
        )
    }

    pub fn resolve_cwd_path(&self, p: &Path) -> PathBuf {
        if p.is_absolute() { p.to_path_buf() } else { self.cwd.join(p) }
    }

    pub fn require_project(&self) -> Result<String> {
        if let Some(ref p) = self.project {
            return Ok(p.clone());
        }
        // Single-project fallback only outside `<home>/projects`, symlinked stores, and nested project DBs.
        let projects_dir = self.home.join("projects");
        let (canon_projects, canon_cwd) = (canon_or(&projects_dir), canon_or(&self.cwd));
        let names = Repo::list_projects(&self.home).unwrap_or_default();
        let inside_projects = canon_cwd.starts_with(&canon_projects)
            || has_nested_project_db(Path::new(""), &canon_cwd)
            || names.iter().any(|p| canon_cwd.starts_with(canon_or(&projects_dir.join(p))));
        if !inside_projects && names.len() == 1 {
            let has_rel = list_resolved_lines_readonly(&self.home, &names[0])
                .is_some_and(|ls| ls.iter().any(|(_, p)| !Path::new(p).is_absolute()));
            if !has_rel {
                return Ok(names[0].clone());
            }
        }
        // A missing WAL index can hide a project from read-only discovery.
        // Surface its diagnostic without inferring membership from the path.
        if let Some(name) = project_folder_holding(&self.home, &canon_cwd)
            && projects_dir.join(&name).join("meta.sqlite-wal").is_file()
        {
            Repo::open_project_db_readonly(&self.home, &name)?;
        }
        let known = if names.is_empty() { String::new() } else { format!(" (available projects: {})", preview(&names, 10)) };
        bail!(
            "cannot detect Layr project from current directory {}; pass --project <name> or cd into a line folder{known}",
            self.cwd.display()
        )
    }

    pub fn global_config(&self) -> Result<GlobalConfig> {
        GlobalConfig::load_or_init(&self.home)
    }

    pub fn project_for_workspace(&self, workspace: Option<&Path>) -> Result<String> {
        self.project
            .clone()
            .or_else(|| workspace?.file_name()?.to_str().map(ToOwned::to_owned))
            .context("pass -p <project> (or a named workspace directory)")
    }

    pub fn project_or(&self, workspace: Option<&Path>, fallback: &str) -> String {
        self.project_for_workspace(workspace).unwrap_or_else(|_| fallback.to_owned())
    }

    pub fn attach_cascade(repo: &mut Repo) {
        if let Ok(cascade) = layr_net::ReadThroughCascade::from_repo(repo)
            && !cascade.is_empty()
        {
            repo.pool = repo.pool.clone().with_fetcher(std::sync::Arc::new(cascade));
        }
    }

    pub fn open_repo_with_cascade(home: &Path, project: &str) -> Result<Repo> {
        let mut repo = Repo::open(home, project)?;
        Self::attach_cascade(&mut repo);
        Ok(repo)
    }

    pub fn open_repo(&self) -> Result<Repo> {
        Self::open_repo_with_cascade(&self.home, &self.require_project()?)
    }

    pub fn active_line(&self) -> String {
        self.line.clone().unwrap_or_else(|| MAIN_LAYER.to_string())
    }

    pub fn open_repo_line(&self) -> Result<(Repo, String)> {
        Ok((self.open_repo()?, self.active_line()))
    }

    /// Refuse `rev` if it names a `refs/remotes/*` ref that the active line's `.git` disagrees on.
    pub fn check_rev_in_active_line(&self, repo: &Repo, rev: Option<&str>) -> Result<()> {
        let Some(rev) = rev.filter(|r| !r.starts_with("run:") && !r.starts_with("crash:")) else { return Ok(()) };
        repo.resolve_rev_in(None, &self.active_line(), MAIN_LAYER, rev).map(drop)
    }

    pub fn open_line(&self) -> Result<(Repo, String, LineRecord)> {
        let (repo, name) = self.open_repo_line()?;
        let line = repo.require_line(&name)?;
        Ok((repo, name, line))
    }

    /// Emit compact single-line JSON for `--json` output across all CLI commands.
    pub fn emit_json<T: Serialize>(&self, value: &T) -> Result<()> {
        crate::output_json(&serde_json::to_string(value)?);
        Ok(())
    }

    pub fn emit_one_or_many<T: Serialize>(&self, items: &[T]) -> Result<()> {
        if let [one] = items { self.emit_json(one) } else { self.emit_json(&items) }
    }

    /// Emit compact JSON when `--json` is active, otherwise run the human-readable formatter.
    pub fn emit_or<T: Serialize>(&self, value: &T, human: impl FnOnce()) -> Result<()> {
        if self.json {
            self.emit_json(value)
        } else {
            human();
            Ok(())
        }
    }
}

fn has_nested_project_db(base: &Path, target: &Path) -> bool {
    target
        .ancestors()
        .take_while(|&cur| cur != base)
        .any(|cur| ProjectDb::probe_layr_project_db(&cur.join("meta.sqlite")) != Some(false))
}

fn list_resolved_lines_readonly(home: &Path, project: &str) -> Option<Vec<(String, String)>> {
    let abs_home = Repo::abs_home_path(home).ok()?;
    let (project_dir, conn) = Repo::open_project_db_readonly(&abs_home, project).ok()?;
    let rows: Vec<(String, String, Option<String>, bool)> =
        if let Ok(mut stmt) = conn.prepare("SELECT name, path, storage_id, is_attached FROM lines") {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).ok()?.flatten().collect()
        } else {
            let mut stmt = conn.prepare("SELECT name, path FROM lines").ok()?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, None, false))).ok()?.flatten().collect()
        };
    Some(
        rows.into_iter()
            .map(|(name, raw, sid, att)| {
                let (path, _) = Repo::resolve_line_path_for(&abs_home, &project_dir, &name, &raw, sid.as_deref(), att);
                (name, path)
            })
            .collect(),
    )
}

/// The one project whose folder holds `canon_cwd`, when that is certain without opening any
/// project. Managed lines live in their own project folder, and attaching refuses paths inside
/// the home or any project folder, so a cwd inside a real (not symlinked) project folder can
/// only belong to that project. A symlinked project entry makes this unsure: `None`.
fn project_folder_holding(home: &Path, canon_cwd: &Path) -> Option<String> {
    let projects_dir = home.join("projects");
    let canon_projects = canonicalize(&projects_dir).ok()?;
    let Some(Component::Normal(first)) = canon_cwd.strip_prefix(&canon_projects).ok()?.components().next() else {
        return None;
    };
    let no_symlinks = read_dir(&projects_dir).ok()?.all(|e| e.and_then(|e| e.file_type()).is_ok_and(|t| !t.is_symlink()));
    no_symlinks.then(|| first.to_string_lossy().into_owned())
}

/// Project names whose lines can hold `canon_cwd`, not yet checked to be Layr projects:
/// [`best_line`] checks each with the same probe that reads its lines.
fn candidate_names(home: &Path, canon_cwd: &Path) -> Vec<String> {
    if let Some(name) = project_folder_holding(home, canon_cwd) {
        return vec![name];
    }
    let mut names: Vec<_> = read_dir(home.join("projects"))
        .map(|entries| entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// The Layr projects whose folder can hold `canon_cwd`.
fn candidate_projects(home: &Path, canon_cwd: &Path) -> Vec<String> {
    match project_folder_holding(home, canon_cwd) {
        Some(name) => {
            if ProjectDb::is_layr_project_db(&home.join("projects").join(&name).join("meta.sqlite")) {
                vec![name]
            } else {
                vec![]
            }
        }
        None => Repo::list_projects(home).unwrap_or_default(),
    }
}

/// The project named by the `.git` link of the line holding `canon_cwd`. A LayrFS line's `.git`
/// links into `<home>/projects/<project>/git/`, so this finds a line on a mount outside the home
/// without opening every project. It is only a hint: the caller still finds the line in that
/// project's own table. A native line's `.git` is a folder and gives no hint.
fn git_link_project(home: &Path, canon_cwd: &Path) -> Option<String> {
    let dot_git = canon_cwd.ancestors().map(|d| d.join(".git")).find(|g| g.lstat_exists())?;
    let target = fs::read_link(dot_git).ok()?;
    let projects_dir = home.join("projects");
    let canon_projects = canon_or(&projects_dir);
    let rel = target.strip_prefix(&projects_dir).or_else(|_| target.strip_prefix(&canon_projects)).ok()?;
    match rel.components().next()? {
        Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// The longest line path among `projects` that holds `canon_cwd`. A line holds the cwd when
/// its folder is the same directory (device and inode) as the cwd or one of its ancestors,
/// which are canonical paths. This equals comparing canonical paths, but costs one `stat` per
/// line instead of a `realpath`, which on a LayrFS mount is a round trip per path component.
fn best_line(home: &Path, projects: &[String], canon_cwd: &Path) -> Option<(usize, String, String, PathBuf)> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let ancestors: Vec<_> = canon_cwd.ancestors().filter_map(|a| metadata(a).ok().map(|m| (a, m.dev(), m.ino()))).collect();
    let mut best = None;
    for pname in projects {
        let Some(lines) = list_resolved_lines_readonly(home, pname) else { continue };
        for (lname, lpath) in lines {
            let raw = Path::new(&lpath);
            if !raw.is_absolute() {
                continue;
            }
            #[cfg(unix)]
            let held = match metadata(raw) {
                Ok(m) => {
                    ancestors.iter().find(|(_, dev, ino)| (*dev, *ino) == (m.dev(), m.ino())).map(|(a, _, _)| a.to_path_buf())
                }
                // A missing line folder can only match by its recorded path.
                Err(_) => canon_cwd.starts_with(raw).then(|| raw.to_path_buf()),
            };
            #[cfg(not(unix))]
            let held = {
                let target = canon_or(raw);
                canon_cwd.starts_with(&target).then_some(target)
            };
            if let Some(lp) = held
                && best.as_ref().is_none_or(|(bl, _, _, _)| lp.as_os_str().len() > *bl)
            {
                best = Some((lp.as_os_str().len(), pname.clone(), lname, lp));
            }
        }
    }
    best
}

fn detect_from_cwd(home: &Path, cwd: &Path) -> Option<(String, Option<String>)> {
    let canon_cwd = canon_or(cwd);
    // Lines of different projects never nest (attaching refuses overlaps, and a LayrFS mount
    // holds the lines of one project), so a line of the hinted project that holds the cwd is
    // the only match. Otherwise check every candidate.
    let hinted = git_link_project(home, &canon_cwd).and_then(|p| best_line(home, &[p], &canon_cwd));
    if let Some((_, proj, line, lp)) = hinted.or_else(|| best_line(home, &candidate_names(home, &canon_cwd), &canon_cwd)) {
        return (!has_nested_project_db(&lp, &canon_cwd)).then_some((proj, Some(line)));
    }
    let projects_dir = home.join("projects");
    for proj in candidate_projects(home, &canon_cwd) {
        let canon_proj = canon_or(&projects_dir.join(&proj));
        if let Ok(rel) = canon_cwd.strip_prefix(&canon_proj) {
            if has_nested_project_db(&canon_proj, &canon_cwd) {
                return None;
            }
            let comps: Vec<_> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            return match comps.first().map(String::as_str) {
                None | Some("runs" | "caches") => Some((proj, None)),
                Some("lines") => match comps.get(1) {
                    Some(ln)
                        if Repo::open_project_db_readonly(home, &proj).ok().is_some_and(|(_, conn)| {
                            conn.query_row("SELECT 1 FROM lines WHERE name = ?1", [ln.as_str()], |_| Ok(())).is_ok()
                        }) =>
                    {
                        None
                    }
                    other => Some((proj, other.cloned())),
                },
                _ => None,
            };
        }
    }
    None
}

#[cfg(unix)]
fn owned_by_euid(path: &Path, regular: bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    path.symlink_metadata().is_ok_and(|m| m.uid() == unsafe { libc::geteuid() } && if regular { m.is_file() } else { m.is_dir() })
}

#[cfg(not(unix))]
fn owned_by_euid(_path: &Path, _regular: bool) -> bool {
    false
}

/// Infer a non-default `LAYR_HOME` from `cwd` when neither `--home` nor `$LAYR_HOME` was given.
/// Matches `<H>/projects/<P>/...` only when `<H>` lies outside `default_home` (and its lines),
/// `<H>`, `projects`, `<P>`, `config.toml`, and `meta.sqlite` are owned by the current user (not
/// symlinks), neither `<H>` (nor any ancestor), `projects`, nor `<P>` is a Git checkout or Layr
/// project DB, and `detect_from_cwd` confirms.
fn infer_home_from_cwd(
    default_home: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
) -> Result<Option<(PathBuf, String, Option<String>)>> {
    let canon_cwd = canon_or(cwd);
    if canon_cwd.starts_with(canon_or(default_home)) {
        return Ok(None);
    }
    let is_git_checkout = |a: &Path| {
        let g = a.join(".git");
        g.symlink_metadata().is_ok_and(|m| !m.is_dir() || g.join("HEAD").lstat_exists())
    };
    let mut checked_default_lines = false;
    for p_dir in canon_cwd.ancestors() {
        let Some(projects_dir) = p_dir.parent().filter(|p| p.file_name().is_some_and(|n| n == "projects")) else { continue };
        let Some(h_dir) = projects_dir.parent() else { continue };
        let (cfg, meta) = (h_dir.join("config.toml"), p_dir.join("meta.sqlite"));
        if !h_dir.join("objects").is_dir()
            || ![(h_dir, false), (projects_dir, false), (p_dir, false), (&cfg, true), (&meta, true)]
                .into_iter()
                .all(|(p, r)| owned_by_euid(p, r))
            || is_git_checkout(projects_dir)
            || is_git_checkout(p_dir)
            || h_dir
                .ancestors()
                .any(|a| is_git_checkout(a) || ProjectDb::probe_layr_project_db(&a.join("meta.sqlite")) != Some(false))
        {
            continue;
        }
        if !checked_default_lines {
            checked_default_lines = true;
            if best_line(default_home, &candidate_names(default_home, &canon_cwd), &canon_cwd).is_some() {
                return Ok(None);
            }
        }
        match ProjectDb::probe_layr_project_db(&meta) {
            Some(false) => continue,
            None => {
                if let Some(pname) = p_dir.file_name().and_then(|n| n.to_str())
                    && explicit_project.is_none_or(|p| p == pname)
                {
                    Repo::open_project_db_readonly(h_dir, pname)?;
                }
                continue;
            }
            Some(true) => {}
        }
        if let Some((proj, line)) = detect_from_cwd(h_dir, cwd)
            && explicit_project.is_none_or(|p| p == proj)
        {
            return Ok(Some((h_dir.to_path_buf(), proj, line)));
        }
    }
    Ok(None)
}

fn detect_from_marker(cwd: &Path) -> Option<(String, Option<String>)> {
    let tmp = canon_or(&env::temp_dir());
    for dir in cwd.ancestors() {
        let cdir = canon_or(dir);
        if dir.parent().is_none() || cdir == tmp {
            break;
        }
        let marker = dir.join(".layr-project");
        if owned_by_euid(&marker, true)
            && fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && m.len() <= 4096)
            && let Ok(raw) = fs::read_to_string(&marker)
        {
            let mut parts = raw.trim().split(':');
            if let Some(p) = parts.next().filter(|s| !s.is_empty() && Repo::validate_open_project_name(s).is_ok()) {
                let l = parts.next().filter(|s| !s.is_empty()).map(str::to_string);
                return Some((p.to_string(), l));
            }
        }
        // Do not walk above a Git checkout boundary into parent/shared directories.
        let g = dir.join(".git");
        if g.symlink_metadata().is_ok_and(|m| !m.is_dir() || g.join("HEAD").lstat_exists()) {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A line outside the home is found by its `.git` link without opening other projects, a
    /// wrong or missing link falls back to checking every project, and a cwd reached through a
    /// symlink matches its line by directory identity, as canonical paths would.
    #[cfg(unix)]
    #[test]
    fn cwd_detection_takes_the_git_link_hint_and_matches_lines_by_identity() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("layr-ctx-hint-{}-{nanos}", std::process::id()));
        let home = base.join("home");
        let _a = Repo::init(&home, "a").unwrap();
        let b = Repo::init(&home, "b").unwrap();
        let work = base.join("outside/work");
        b.line_new("att", None, Some(&work)).unwrap();
        fs::create_dir_all(work.join("src")).unwrap();
        let want = Some(("b".to_owned(), Some("att".to_owned())));
        // A plain `.git` folder gives no hint: every project is checked.
        assert_eq!(git_link_project(&home, &work), None);
        assert_eq!(detect_from_cwd(&home, &work.join("src")), want);
        // A `.git` link into project `b` (as on a LayrFS line) names `b`.
        fs::remove_file(work.join(".git")).unwrap();
        std::os::unix::fs::symlink(home.join("projects/b/git/att.git"), work.join(".git")).unwrap();
        assert_eq!(git_link_project(&home, &work.join("src")).as_deref(), Some("b"));
        assert_eq!(detect_from_cwd(&home, &work.join("src")), want);
        // A link into a project without that line is only a hint: the scan still finds `b`.
        fs::remove_file(work.join(".git")).unwrap();
        std::os::unix::fs::symlink(home.join("projects/a/git/att.git"), work.join(".git")).unwrap();
        assert_eq!(git_link_project(&home, &work).as_deref(), Some("a"));
        assert_eq!(detect_from_cwd(&home, &work.join("src")), want);
        // A cwd reached through a symlinked folder still matches the line.
        let link = base.join("link");
        std::os::unix::fs::symlink(&work, &link).unwrap();
        assert_eq!(detect_from_cwd(&home, &link.join("src")), want);
        // A cwd inside a project folder opens only that project and still finds its lines.
        assert_eq!(detect_from_cwd(&home, &b.project_dir.join("lines/main")), Some(("b".to_owned(), Some("main".to_owned()))));
        let _ = fs::remove_dir_all(&base);
    }

    /// An application's own `meta.sqlite` below a line, a project database copied into the line
    /// root and a symlinked project folder do not change which line holds the cwd.
    #[cfg(unix)]
    #[test]
    fn cwd_detection_ignores_foreign_databases_and_follows_a_linked_project() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("layr-ctx-foreign-{}-{nanos}", std::process::id()));
        let home = base.join("home");
        let (repo, other) = (Repo::init(&home, "demo").unwrap(), Repo::init(&home, "other").unwrap());
        let main = repo.project_dir.join("lines/main");
        let app = main.join("app_data");
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("meta.sqlite"), b"not a Layr database").unwrap();
        fs::copy(other.project_dir.join("meta.sqlite"), main.join("meta.sqlite")).unwrap();
        let want = Some(("demo".to_owned(), Some("main".to_owned())));
        assert_eq!(detect_from_cwd(&home, &app), want);
        assert_eq!(detect_from_cwd(&home, &main), want);
        assert_eq!(fs::read(app.join("meta.sqlite")).unwrap(), b"not a Layr database");
        let store = base.join("store");
        fs::rename(&repo.project_dir, &store).unwrap();
        std::os::unix::fs::symlink(&store, &repo.project_dir).unwrap();
        assert_eq!(detect_from_cwd(&home, &app), want);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cwd_detection_supports_runs_and_blocks_nested_or_internal_fallback() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("layr-ctx-r40-{}-{nanos}", std::process::id()));
        let home = base.join("home");
        let org = Repo::init(&home, "org").unwrap();
        let nested_git = org.project_dir.join("git/lines/main");
        fs::create_dir_all(&nested_git).unwrap();
        // Single registered project: internal `git/` dir must NOT fall back to `org`!
        let ctx_git = CliCtx::resolve_at(Some(home.clone()), None, None, false, nested_git).unwrap();
        assert!(ctx_git.require_project().is_err(), "single-project fallback must not match inside projects/org/git/");
        // Nested legacy project under `caches/app` must NOT fall back to `org`!
        let nested_leg = org.project_dir.join("caches/app");
        fs::create_dir_all(nested_leg.join("lines/main")).unwrap();
        fs::copy(org.project_dir.join("meta.sqlite"), nested_leg.join("meta.sqlite")).unwrap();
        let ctx_leg = CliCtx::resolve_at(Some(home.clone()), None, None, false, nested_leg.join("lines/main")).unwrap();
        assert!(ctx_leg.require_project().is_err(), "nested legacy project must not fall back to parent org");
        // Two projects: `projects/org/runs/run-1` and `projects/org/lines` MUST detect `org`!
        let _other = Repo::init(&home, "other").unwrap();
        let run_dir = org.project_dir.join("runs/run-1");
        fs::create_dir_all(&run_dir).unwrap();
        let ctx_run = CliCtx::resolve_at(Some(home.clone()), None, None, false, run_dir).unwrap();
        assert_eq!(ctx_run.project.as_deref(), Some("org"), "layr run cwd must detect owning project with 2+ projects");
        let ctx_lines = CliCtx::resolve_at(Some(home.clone()), None, None, false, org.project_dir.join("lines")).unwrap();
        assert_eq!(ctx_lines.project.as_deref(), Some("org"));
        // Round 41: `projects/org/caches/feat/build` detects `org` for layr-cc, while nested DB inside a
        // line workspace AND orphaned managed dir whose line name is now `--attach`ed elsewhere are refused!
        let cache_build = org.project_dir.join("caches/feat/build");
        fs::create_dir_all(&cache_build).unwrap();
        let ctx_cache = CliCtx::resolve_at(Some(home.clone()), None, None, false, cache_build).unwrap();
        assert_eq!(ctx_cache.project.as_deref(), Some("org"), "caches subdir without nested DB must detect project");
        let ws_nested = org.project_dir.join("lines/main/.layr-cache/app/lines/main");
        fs::create_dir_all(&ws_nested).unwrap();
        fs::copy(org.project_dir.join("meta.sqlite"), org.project_dir.join("lines/main/.layr-cache/app/meta.sqlite")).unwrap();
        let ctx_ws_nested = CliCtx::resolve_at(Some(home.clone()), None, None, false, ws_nested).unwrap();
        assert!(ctx_ws_nested.project.is_none(), "nested legacy project inside line workspace must not resolve to parent");
        let ext_topic = base.join("ext/lines/topic");
        fs::create_dir_all(&ext_topic).unwrap();
        let orphan_topic = org.project_dir.join("lines/topic");
        fs::create_dir_all(&orphan_topic).unwrap();
        org.line_new("topic", None, Some(&ext_topic)).unwrap();
        let ctx_orphan = CliCtx::resolve_at(Some(home.clone()), None, None, false, orphan_topic).unwrap();
        assert!(ctx_orphan.project.is_none(), "orphaned managed dir must not select an --attach line at another path");
        // Round 42: single-project fallback must NOT fire inside a nested project under an external `--attach`!
        let home_one = base.join("home_one");
        let p_one = Repo::init(&home_one, "sole").unwrap();
        let ext_ws = base.join("ext_ws_one");
        fs::create_dir_all(&ext_ws).unwrap();
        p_one.line_new("ws", None, Some(&ext_ws)).unwrap();
        let nested_in_ext = ext_ws.join(".layr-cache/child/lines/main");
        fs::create_dir_all(&nested_in_ext).unwrap();
        fs::copy(p_one.project_dir.join("meta.sqlite"), ext_ws.join(".layr-cache/child/meta.sqlite")).unwrap();
        let ctx_ext_nested = CliCtx::resolve_at(Some(home_one), None, None, false, nested_in_ext).unwrap();
        assert!(
            ctx_ext_nested.require_project().is_err(),
            "single-project fallback must refuse nested project inside external --attach"
        );
        // Relocated home: managed line paths must rebind to the new `<home>/projects/<p>/lines/<name>`,
        // and recreating the stale pre-relocation directory must NOT match the relocated project!
        let old_home = base.join("reloc_old");
        let new_home = base.join("reloc_new");
        let reloc_proj = Repo::init(&old_home, "moved").unwrap();
        let old_main = reloc_proj.project_dir.join("lines/main");
        drop(reloc_proj);
        fs::rename(&old_home, &new_home).unwrap();
        fs::create_dir_all(&old_main).unwrap();
        let new_main = new_home.join("projects/moved/lines/main");
        let ctx_moved = CliCtx::resolve_at(Some(new_home.clone()), None, None, false, new_main).unwrap();
        assert_eq!(ctx_moved.project.as_deref(), Some("moved"), "relocated managed workspace must still be discovered");
        assert_eq!(ctx_moved.line.as_deref(), Some("main"));
        let ctx_stale_old = CliCtx::resolve_at(Some(new_home), None, None, false, old_main).unwrap();
        assert!(ctx_stale_old.project.is_none(), "recreated pre-relocation path must not match relocated project");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn infer_home_from_cwd_detects_custom_home_and_enforces_boundaries() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("layr-ctx-infer-{}-{nanos}", std::process::id()));
        let default_home = base.join("default_home");
        let host = Repo::init(&default_home, "host").unwrap();

        // 1. Legitimate custom home `<H>/projects/attar/lines/main/sub` (and symlinked path).
        let custom_home = base.join("custom_home");
        let attar = Repo::init(&custom_home, "attar").unwrap();
        let sub = attar.project_dir.join("lines/main/src");
        fs::create_dir_all(&sub).unwrap();
        let want = Some((custom_home.clone(), "attar".to_owned(), Some("main".to_owned())));
        assert_eq!(infer_home_from_cwd(&default_home, &sub, None).unwrap(), want);
        assert_eq!(infer_home_from_cwd(&default_home, &sub, Some("attar")).unwrap(), want);
        assert_eq!(infer_home_from_cwd(&default_home, &sub, Some("other")).unwrap(), None);
        let link = base.join("custom_link");
        std::os::unix::fs::symlink(&custom_home, &link).unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &link.join("projects/attar/lines/main/src"), None).unwrap(), want);
        // Internal project subdirs like `git/` or `common.git/` must NOT infer.
        let internal_git = attar.project_dir.join("git/main");
        fs::create_dir_all(&internal_git).unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &internal_git, None).unwrap(), None);
        assert_eq!(infer_home_from_cwd(&default_home, &attar.project_dir.join("common.git"), None).unwrap(), None);

        // 2. Fake home nested inside default home (including via symlinked default_home) is refused.
        let nested_in_default = host.project_dir.join("lines/main/fake-home");
        let evil1 = Repo::init(&nested_in_default, "evil1").unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil1.project_dir.join("lines/main"), None).unwrap(), None);
        let default_link = base.join("default_home_link");
        std::os::unix::fs::symlink(&default_home, &default_link).unwrap();
        assert_eq!(infer_home_from_cwd(&default_link, &evil1.project_dir.join("lines/main"), None).unwrap(), None);

        // 3. Fake home nested inside an `--attach` line of default home (even with `.git` removed) is refused.
        let attached = base.join("attached_ws");
        fs::create_dir_all(&attached).unwrap();
        host.line_new("att", None, Some(&attached)).unwrap();
        let _ = fs::remove_file(attached.join(".git")).or_else(|_| fs::remove_dir_all(attached.join(".git")));
        let nested_in_att = attached.join("fake-home");
        let evil2 = Repo::init(&nested_in_att, "evil2").unwrap();
        let evil2_main = evil2.project_dir.join("lines/main");
        assert_eq!(infer_home_from_cwd(&default_home, &evil2_main, None).unwrap(), None);
        let mut ctx_att_nested = CliCtx::explicit(Some(default_home.clone()), None, None, false, evil2_main).unwrap();
        ctx_att_nested.discover_from_cwd(true).unwrap();
        assert_eq!(ctx_att_nested.home, default_home, "nested fake home in attached line without .git must not hijack home");
        assert!(ctx_att_nested.project.is_none());

        // 4. Fake home inside or AT the root of an untrusted Git checkout (or on `p_dir`) is refused,
        //    while a stray empty `.git/` directory on an ancestor volume mount does not block a real home.
        let git_checkout = base.join("untrusted_git");
        fs::create_dir_all(git_checkout.join(".git")).unwrap();
        fs::write(git_checkout.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let evil3 = Repo::init(git_checkout.join("fake-home"), "evil3").unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil3.project_dir.join("lines/main"), None).unwrap(), None);
        let git_root_home = base.join("untrusted_git_root");
        let evil3_root = Repo::init(&git_root_home, "evil3root").unwrap();
        fs::create_dir_all(git_root_home.join(".git")).unwrap();
        fs::write(git_root_home.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil3_root.project_dir.join("lines/main"), None).unwrap(), None);
        let git_pdir_home = base.join("untrusted_git_pdir");
        let evil3_pdir = Repo::init(&git_pdir_home, "evil3pdir").unwrap();
        fs::create_dir_all(evil3_pdir.project_dir.join(".git")).unwrap();
        fs::write(evil3_pdir.project_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil3_pdir.project_dir.join("lines/main"), None).unwrap(), None);
        let git_wt = base.join("untrusted_git_wt");
        fs::create_dir_all(&git_wt).unwrap();
        fs::write(git_wt.join(".git"), "gitdir: /tmp/somewhere\n").unwrap();
        let evil3b = Repo::init(git_wt.join("fake-home"), "evil3b").unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil3b.project_dir.join("lines/main"), None).unwrap(), None);
        let mount_root = base.join("mount_with_empty_dot_git");
        fs::create_dir_all(mount_root.join(".git")).unwrap();
        let valid_under_mount = mount_root.join("layr-home");
        let valid_proj = Repo::init(&valid_under_mount, "valid").unwrap();
        assert_eq!(
            infer_home_from_cwd(&default_home, &valid_proj.project_dir.join("lines/main"), None).unwrap(),
            Some((valid_under_mount, "valid".to_owned(), Some("main".to_owned())))
        );

        // 5. Fake home missing `objects/` or with symlinked `config.toml` / `meta.sqlite` is refused.
        let no_objs = base.join("no_objs_home");
        let evil4 = Repo::init(&no_objs, "evil4").unwrap();
        fs::remove_dir_all(no_objs.join("objects")).unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil4.project_dir.join("lines/main"), None).unwrap(), None);
        let sym_cfg_home = base.join("sym_cfg_home");
        let evil5 = Repo::init(&sym_cfg_home, "evil5").unwrap();
        let real_cfg = base.join("real_cfg.toml");
        fs::rename(sym_cfg_home.join("config.toml"), &real_cfg).unwrap();
        std::os::unix::fs::symlink(&real_cfg, sym_cfg_home.join("config.toml")).unwrap();
        assert_eq!(infer_home_from_cwd(&default_home, &evil5.project_dir.join("lines/main"), None).unwrap(), None);

        // 6. `.layr-project` marker inside a custom home does not override custom-home inference,
        //    and an indeterminate SQLite DB (nonempty WAL without `-shm`) fails fast instead of
        //    silently redirecting to the default home or switching homes on duplicate project names.
        fs::write(sub.join(".layr-project"), "marker-proj:marker-line\n").unwrap();
        let mut ctx_marker = CliCtx::explicit(Some(default_home.clone()), None, None, false, sub.clone()).unwrap();
        ctx_marker.discover_from_cwd(true).unwrap();
        assert_eq!(ctx_marker.home, custom_home);
        assert_eq!(ctx_marker.project.as_deref(), Some("attar"));
        assert_eq!(ctx_marker.line.as_deref(), Some("main"));

        let wal_home = base.join("wal_custom_home");
        let wal_proj = Repo::init(&wal_home, "walproj").unwrap();
        let wal_main = wal_proj.project_dir.join("lines/main");
        drop(wal_proj);
        fs::write(wal_home.join("projects/walproj/meta.sqlite-wal"), vec![0u8; 4096]).unwrap();
        let _ = fs::remove_file(wal_home.join("projects/walproj/meta.sqlite-shm"));
        let mut ctx_wal = CliCtx::explicit(Some(default_home.clone()), None, None, false, wal_main.clone()).unwrap();
        assert!(
            ctx_wal.discover_from_cwd(true).is_err(),
            "unreadable WAL custom DB must surface error instead of falling back to default home"
        );
        // Duplicate project name with nonempty WAL in default home must NOT switch to custom home.
        let dup_def = Repo::init(&default_home, "dup").unwrap();
        let dup_cus = Repo::init(&custom_home, "dup").unwrap();
        let dup_cus_main = dup_cus.project_dir.join("lines/main");
        drop((dup_def, dup_cus));
        fs::write(default_home.join("projects/dup/meta.sqlite-wal"), vec![0u8; 4096]).unwrap();
        let _ = fs::remove_file(default_home.join("projects/dup/meta.sqlite-shm"));
        let mut ctx_dup = CliCtx::explicit(Some(default_home.clone()), Some("dup".into()), None, false, dup_cus_main).unwrap();
        ctx_dup.discover_from_cwd(true).unwrap();
        assert_eq!(ctx_dup.home, default_home, "indeterminate default-home project must not redirect -p dup to custom home");

        // 7. `.layr-project` stops at `.git` checkout boundaries and ignores markers in temp_dir.
        let marker_parent = base.join("marker_parent");
        let git_repo_dir = marker_parent.join("repo");
        fs::create_dir_all(git_repo_dir.join(".git")).unwrap();
        fs::write(git_repo_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(git_repo_dir.join("sub")).unwrap();
        fs::write(marker_parent.join(".layr-project"), "hijacked:main\n").unwrap();
        assert_eq!(detect_from_marker(&git_repo_dir.join("sub")), None, "marker walk must stop at .git boundary");
        // Marker inside temp_dir itself is skipped (cannot poison all subdirectories of /tmp).
        let direct_sub = base.join("no_marker_here");
        fs::create_dir_all(&direct_sub).unwrap();
        assert!(detect_from_marker(&direct_sub).is_none());

        let _ = fs::remove_dir_all(&base);
    }
}
