//! Canonical Git interoperability for `Layer("main")` (ADR-0003, ADR-0005).
//!
//! Because `Layer("main")` stores canonical Git SHA-1 blobs, trees, and commits in
//! `~/.layr/objects/git/`, a Line's native `.git/` directory needs only `HEAD`, `refs/`,
//! `config` (`core.splitIndex`, `core.checkStat=minimal`), and `objects/info/alternates`
//! pointing at `~/.layr/objects/git` — zero pack duplication and zero private-layer leakage!

use anyhow::{bail, Context, Result};
use layr_objects::{GitObjKind, GitOid, ObjectPool};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Ensure a line's native `.git/` control directory exists (either directly or linked via
/// `.layr-git/`), pointing `objects/info/alternates` to `pool.git_objects_dir()`.
pub fn sync_line_dot_git(
    line_dir: &Path,
    dot_git_dir: &Path,
    pool: &ObjectPool,
    branch_name: &str,
    head_oid: Option<&GitOid>,
    all_main_refs: &BTreeMap<String, GitOid>,
) -> Result<()> {
    fs::create_dir_all(dot_git_dir.join("objects/info"))?;
    fs::create_dir_all(dot_git_dir.join("refs/heads"))?;
    fs::create_dir_all(dot_git_dir.join("refs/tags"))?;

    // Point alternates directly at the canonical public-only Git object store.
    let alt_path = dot_git_dir.join("objects/info/alternates");
    let alt_content = format!("{}\n", pool.git_objects_dir().display());
    fs::write(&alt_path, alt_content)?;

    // Fast git config per ADR-0005 / benchmarks (`core.splitIndex`, `core.checkStat=minimal`).
    let cfg_path = dot_git_dir.join("config");
    if !cfg_path.is_file() {
        let cfg = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tsplitIndex = true\n";
        fs::write(&cfg_path, cfg)?;
    }

    // Write refs for `Layer("main")` ONLY.
    for (ref_name, oid) in all_main_refs {
        if let Some(rel) = ref_name.strip_prefix("refs/") {
            let rp = dot_git_dir.join("refs").join(rel);
            if let Some(p) = rp.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&rp, format!("{oid}\n"))?;
        }
    }

    if let Some(oid) = head_oid {
        let branch_ref = format!("refs/heads/{branch_name}");
        let rp = dot_git_dir.join(&branch_ref);
        if let Some(p) = rp.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&rp, format!("{oid}\n"))?;
        fs::write(dot_git_dir.join("HEAD"), format!("ref: {branch_ref}\n"))?;
    } else {
        fs::write(dot_git_dir.join("HEAD"), format!("ref: refs/heads/{branch_name}\n"))?;
    }

    // If dot_git_dir is outside line_dir (e.g. native cache root for LayrFS mount),
    // expose it inside line_dir via a managed symlink.
    let line_dot_git = line_dir.join(".git");
    if dot_git_dir != line_dot_git {
        if line_dot_git.symlink_metadata().is_ok() {
            let meta = fs::symlink_metadata(&line_dot_git)?;
            if meta.file_type().is_symlink() {
                let cur = fs::read_link(&line_dot_git)?;
                if cur != dot_git_dir {
                    let _ = fs::remove_file(&line_dot_git);
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(dot_git_dir, &line_dot_git)?;
                }
            }
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink(dot_git_dir, &line_dot_git)?;
        }
    }
    Ok(())
}

/// Push `Layer("main")` canonical Git commits to any Git remote (local bare repo, SSH, HTTPS/GitHub)
/// using a tiny temporary bare git staging dir whose `alternates` points ONLY at `pool.git_objects_dir()`.
/// Private layers are physically absent from `pool.git_objects_dir()`, guaranteeing zero leakage.
pub fn git_push_public(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
) -> Result<()> {
    let tmp = make_temp_git_bridge(pool)?;
    let _guard = TempDirGuard(tmp.clone());

    let ref_path = tmp.join(remote_ref);
    if let Some(p) = ref_path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(&ref_path, format!("{local_oid}\n"))?;

    let status = Command::new("git")
        .arg("--git-dir")
        .arg(&tmp)
        .args(["push", remote_url, &format!("{local_oid}:{remote_ref}")])
        .output()
        .context("spawn git push")?;
    if !status.status.success() {
        bail!(
            "git push to {remote_url} failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        );
    }
    Ok(())
}

/// Fetch a ref from a Git remote (local bare repo, SSH, HTTPS/GitHub) and import all
/// canonical Git objects (commits, trees, blobs) into `pool.git_objects_dir()`.
/// Returns the fetched tip `GitOid` and all imported `GitOid`s.
pub fn git_fetch_public(
    pool: &ObjectPool,
    remote_url: &str,
    remote_ref: &str,
) -> Result<(GitOid, Vec<GitOid>)> {
    let tmp = make_temp_git_bridge(pool)?;
    let _guard = TempDirGuard(tmp.clone());

    let out = Command::new("git")
        .arg("--git-dir")
        .arg(&tmp)
        .args(["fetch", "--no-tags", remote_url, &format!("{remote_ref}:refs/tmp/fetched")])
        .output()
        .context("spawn git fetch")?;
    if !out.status.success() {
        bail!(
            "git fetch from {remote_url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let tip_out = Command::new("git")
        .arg("--git-dir")
        .arg(&tmp)
        .args(["rev-parse", "refs/tmp/fetched"])
        .output()?;
    if !tip_out.status.success() {
        bail!("git rev-parse refs/tmp/fetched failed");
    }
    let tip = GitOid::from_hex(std::str::from_utf8(&tip_out.stdout)?)?;

    // Unpack any packfiles into loose objects and import them into `pool`.
    let imported = import_git_dir_objects(&tmp, pool, &tip)?;
    Ok((tip, imported))
}

/// Import reachable canonical Git objects starting at `tip` from any existing `.git` directory
/// into `pool`. Used both by `git_fetch_public` and `layr init --from-git` / `import-v1`.
pub fn import_git_dir_objects(
    git_dir: &Path,
    pool: &ObjectPool,
    tip: &GitOid,
) -> Result<Vec<GitOid>> {
    let rev_list = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-list", "--objects", &tip.to_hex()])
        .output()
        .context("git rev-list --objects")?;
    if !rev_list.status.success() {
        bail!("git rev-list failed: {}", String::from_utf8_lossy(&rev_list.stderr));
    }

    let mut imported = Vec::new();
    let mut seen = HashSet::new();
    for line in String::from_utf8_lossy(&rev_list.stdout).lines() {
        let Some(hex_oid) = line.split_whitespace().next() else { continue };
        let oid = GitOid::from_hex(hex_oid)?;
        if !seen.insert(oid) || pool.has_git(&oid) {
            continue;
        }
        let kind_out = Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["cat-file", "-t", hex_oid])
            .output()?;
        if !kind_out.status.success() {
            continue;
        }
        let kind = GitObjKind::from_str(std::str::from_utf8(&kind_out.stdout)?.trim())?;
        let body_out = Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["cat-file", kind.as_str(), hex_oid])
            .output()?;
        if !body_out.status.success() {
            bail!("git cat-file failed for {hex_oid}");
        }
        let stored = pool.put_git_object(kind, &body_out.stdout)?;
        if stored != oid {
            bail!("canonical Git SHA mismatch on import: git={oid}, layr={stored}");
        }
        imported.push(oid);
    }
    Ok(imported)
}

fn make_temp_git_bridge(pool: &ObjectPool) -> Result<PathBuf> {
    let tmp = std::env::temp_dir().join(format!(
        "layr2-gitbridge-{}-{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    fs::create_dir_all(tmp.join("objects/info"))?;
    fs::create_dir_all(tmp.join("refs/heads"))?;
    fs::write(tmp.join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(tmp.join("config"), "[core]\n\trepositoryformatversion = 0\n\tbare = true\n")?;
    fs::write(tmp.join("objects/info/alternates"), format!("{}\n", pool.git_objects_dir().display()))?;
    Ok(tmp)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
