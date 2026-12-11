use anyhow::{anyhow, bail, Result};
use layr_core::{layr_home, Repo};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolved CLI context: `~/.layr` home, active project name, active line name, and cwd.
#[derive(Clone, Debug)]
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

    pub fn resolve_at(
        home_flag: Option<PathBuf>,
        project_flag: Option<String>,
        line_flag: Option<String>,
        json: bool,
        cwd: PathBuf,
    ) -> Result<Self> {
        let home = match home_flag {
            Some(p) => p,
            None => layr_home(),
        };

        // Keep explicit flags/env separate from cwd-inferred selections so long-lived servers
        // (e.g. `layr mcp serve`) can resolve per-request `cwd` overrides accurately.
        let explicit_project = project_flag.or_else(|| env::var("LAYR_PROJECT").ok());
        let explicit_line = line_flag.or_else(|| env::var("LAYR_LINE").ok());

        let mut project = explicit_project.clone();
        let mut line = explicit_line.clone();

        // Auto-detect `<home>/projects/<project>/lines/<line>` (or registered line path) from cwd
        if project.is_none() || line.is_none() {
            if let Some((det_p, det_l)) = detect_from_cwd(&home, &cwd) {
                match (&project, &det_p) {
                    (None, _) => {
                        project = Some(det_p);
                        if line.is_none() {
                            line = det_l;
                        }
                    }
                    (Some(cur_p), dp) if cur_p == dp => {
                        if line.is_none() {
                            line = det_l;
                        }
                    }
                    _ => {}
                }
            }
        }

        // Also check `.layr-project` marker walking up from cwd
        if project.is_none() {
            if let Some((det_p, det_l)) = detect_from_marker(&cwd) {
                project = Some(det_p);
                if line.is_none() {
                    line = det_l;
                }
            }
        }

        Ok(Self {
            home,
            project,
            line,
            explicit_project,
            explicit_line,
            json,
            cwd,
        })
    }

    /// Resolve a request-scoped context for an optional `cwd` override (used by `layr mcp serve`).
    /// Relative paths resolve against `self.cwd`; non-directory paths fail fast.
    pub fn for_cwd(&self, cwd_override: Option<&str>, json: bool) -> Result<Self> {
        let target_cwd = match cwd_override {
            Some(raw) if !raw.trim().is_empty() => {
                let p = PathBuf::from(raw);
                let resolved = if p.is_absolute() { p } else { self.cwd.join(p) };
                if !resolved.is_dir() {
                    bail!("requested cwd '{}' is not an existing directory", resolved.display());
                }
                resolved
            }
            _ => self.cwd.clone(),
        };
        Self::resolve_at(
            Some(self.home.clone()),
            self.explicit_project.clone(),
            self.explicit_line.clone(),
            json,
            target_cwd,
        )
    }

    pub fn require_project(&self) -> Result<String> {
        if let Some(ref p) = self.project {
            return Ok(p.clone());
        }
        // If there is exactly one project under `<home>/projects`, select it automatically!
        let projects_dir = self.home.join("projects");
        if let Ok(rd) = fs::read_dir(&projects_dir) {
            let names: Vec<String> = rd
                .flatten()
                .filter(|e| e.path().join("meta.sqlite").is_file())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            if names.len() == 1 {
                return Ok(names[0].clone());
            }
        }
        Err(anyhow!(
            "cannot detect Layr project from current directory {}; pass --project <name> or cd into a line folder",
            self.cwd.display()
        ))
    }

    pub fn open_repo(&self) -> Result<Repo> {
        let project = self.require_project()?;
        let mut repo = Repo::open(&self.home, &project)?;
        if let Ok(cascade) = layr_net::ReadThroughCascade::from_repo(&repo) {
            if !cascade.is_empty() {
                repo.pool = repo.pool.with_fetcher(std::sync::Arc::new(cascade));
            }
        }
        Ok(repo)
    }

    pub fn active_line(&self) -> String {
        self.line.clone().unwrap_or_else(|| "main".to_string())
    }

    /// Emit compact single-line JSON for `--json` output across all CLI commands.
    pub fn emit_json<T: serde::Serialize>(&self, value: &T) -> Result<()> {
        println!("{}", serde_json::to_string(value)?);
        Ok(())
    }
}

fn detect_from_cwd(home: &Path, cwd: &Path) -> Option<(String, Option<String>)> {
    let projects_dir = home.join("projects");
    let canon_projects = fs::canonicalize(&projects_dir).unwrap_or(projects_dir);
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    if let Ok(rel) = canon_cwd.strip_prefix(&canon_projects) {
        let comps: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect();
        if !comps.is_empty() {
            let proj = comps[0].clone();
            let line = if comps.len() >= 3 && comps[1] == "lines" {
                Some(comps[2].clone())
            } else {
                None
            };
            return Some((proj, line));
        }
    }

    // Fallback: match any registered line path in `<home>/projects/*/meta.sqlite`
    if let Ok(rd) = fs::read_dir(&canon_projects) {
        for entry in rd.flatten() {
            let pdir = entry.path();
            if !pdir.join("meta.sqlite").is_file() {
                continue;
            }
            let pname = entry.file_name().to_string_lossy().to_string();
            if let Ok(repo) = Repo::open(home, &pname) {
                if let Ok(lines) = repo.list_lines() {
                    for l in lines {
                        let lp = fs::canonicalize(&l.path).unwrap_or_else(|_| PathBuf::from(&l.path));
                        if canon_cwd.starts_with(&lp) {
                            return Some((pname, Some(l.name)));
                        }
                    }
                }
            }
        }
    }

    None
}

fn detect_from_marker(cwd: &Path) -> Option<(String, Option<String>)> {
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let marker = dir.join(".layr-project");
        if marker.is_file() {
            if let Ok(raw) = fs::read_to_string(&marker) {
                let mut parts = raw.trim().split(':');
                if let Some(p) = parts.next() {
                    if !p.is_empty() {
                        let l = parts.next().filter(|s| !s.is_empty()).map(str::to_string);
                        return Some((p.to_string(), l));
                    }
                }
            }
        }
        cur = dir.parent();
    }
    None
}
