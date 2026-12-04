//! One-shot non-destructive migrator from Layr v1 (`LAYR_ROOT`) stores or Git repositories
//! into Layr v2 (`~/.layr`) per the v2 migration plan.
//!
//! Strictly READ-ONLY on the source v1 store — never mutates, deletes, or locks v1 files.

use crate::context::CliCtx;
use anyhow::{bail, Result};
use layr_core::{short_oid, Repo};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Serialize)]
pub struct ImportV1Report {
    pub project: String,
    pub source: String,
    pub imported_refs: Vec<(String, String)>,
    pub main_oid: Option<String>,
    pub main_line_path: String,
}

/// Import a Layr v1 store (`<v1_root>/projects/<project>`) or bare/non-bare Git directory
/// into Layr v2 without touching the source.
pub fn cmd_import_v1(
    ctx: &CliCtx,
    v1_path: PathBuf,
    project_override: Option<String>,
) -> Result<()> {
    // Detect layout:
    // 1) v1 store root (`<v1_path>/projects/<proj>/...`)
    // 2) single v1 project dir (`<v1_path>/lines/main` or `<v1_path>/repo.git` or `<v1_path>/.git`)
    let targets: Vec<(String, PathBuf)> = discover_v1_projects(&v1_path, project_override.as_deref())?;
    if targets.is_empty() {
        bail!(
            "no importable Layr v1 project or Git repository found at {}",
            v1_path.display()
        );
    }

    let mut reports = Vec::new();
    for (proj_name, git_dir) in targets {
        let repo = Repo::init(&ctx.home, &proj_name)?;
        let mut imported_refs = Vec::new();
        let mut main_oid: Option<String> = None;

        // Discover all refs/heads/* and HEAD in the source git dir (read-only!)
        let refs = list_git_refs(&git_dir)?;
        for (ref_name, _sha) in &refs {
            if let Ok(oid) = repo.import_from_git_dir(&git_dir, ref_name) {
                let hex = oid.to_hex();
                let _ = repo.set_ref("main", ref_name, &hex, false);
                if ref_name == "refs/heads/main" || main_oid.is_none() {
                    main_oid = Some(hex.clone());
                }
                imported_refs.push((ref_name.clone(), hex));
            }
        }
        if main_oid.is_none() {
            if let Ok(oid) = repo.import_from_git_dir(&git_dir, "HEAD") {
                let hex = oid.to_hex();
                let _ = repo.set_ref("main", "refs/heads/main", &hex, false);
                imported_refs.push(("refs/heads/main".into(), hex.clone()));
                main_oid = Some(hex);
            }
        }

        // Materialize main line at imported main head
        let mut main_line = repo.get_line("main")?.unwrap();
        if let Some(ref oid) = main_oid {
            main_line.layer_heads.insert("main".into(), oid.clone());
            repo.db.write(|tx| {
                tx.execute(
                    "UPDATE lines SET layer_heads_json = ?1 WHERE name = 'main'",
                    rusqlite::params![serde_json::to_string(&main_line.layer_heads)?],
                )?;
                Ok(())
            })?;
            repo.materialize_line_layers(&main_line)?;
            let _ = repo.refresh_line_git("main");
        }

        reports.push(ImportV1Report {
            project: proj_name,
            source: git_dir.display().to_string(),
            imported_refs,
            main_oid,
            main_line_path: main_line.path,
        });
    }

    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        for r in &reports {
            println!(
                "Imported project '{}' from {} ({} refs, main={})",
                r.project,
                r.source,
                r.imported_refs.len(),
                r.main_oid.as_deref().map(short_oid).unwrap_or_else(|| "empty".into())
            );
            println!("  v2 main line: {}", r.main_line_path);
        }
    }
    Ok(())
}

fn discover_v1_projects(root: &Path, filter: Option<&str>) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();

    // Case A: `<root>/projects/<name>` (standard Layr v1 store layout!)
    let projects_dir = root.join("projects");
    if projects_dir.is_dir() {
        for entry in fs::read_dir(&projects_dir)? {
            let entry = entry?;
            let pdir = entry.path();
            if !pdir.is_dir() {
                continue;
            }
            let pname = entry.file_name().to_string_lossy().to_string();
            if let Some(f) = filter {
                if pname != f {
                    continue;
                }
            }
            if let Some(git_dir) = find_git_dir_in_v1_project(&pdir) {
                out.push((pname, git_dir));
            }
        }
        return Ok(out);
    }

    // Case B: single v1 project dir or standard Git repo
    if let Some(git_dir) = find_git_dir_in_v1_project(root) {
        let pname = filter
            .map(str::to_string)
            .or_else(|| root.file_name().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "imported".to_string());
        out.push((pname, git_dir));
    }

    Ok(out)
}

fn find_git_dir_in_v1_project(dir: &Path) -> Option<PathBuf> {
    let candidates = [
        dir.join("repo.git"),
        dir.join(".git"),
        dir.join("lines/main/.git"),
        dir.to_path_buf(),
    ];
    for c in candidates {
        if c.join("HEAD").is_file() && c.join("objects").is_dir() {
            return Some(c);
        }
    }
    None
}

fn list_git_refs(git_dir: &Path) -> Result<Vec<(String, String)>> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads"])
        .output()?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let mut refs = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        if let (Some(r), Some(oid)) = (parts.next(), parts.next()) {
            refs.push((r.to_string(), oid.to_string()));
        }
    }
    Ok(refs)
}
