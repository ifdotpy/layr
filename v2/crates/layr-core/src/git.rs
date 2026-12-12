//! Canonical Git interoperability for `Layer("main")` (ADR-0003, ADR-0005).
//!
//! Because `Layer("main")` stores canonical Git SHA-1 blobs, trees, and commits in
//! `~/.layr/objects/git/`, a Line's native `.git/` directory needs only `HEAD`, `refs/`,
//! `config` (`core.splitIndex`, `core.checkStat=minimal`), and `objects/info/alternates`
//! pointing at `~/.layr/objects/git` — zero pack duplication and zero private-layer leakage!

use anyhow::{anyhow, bail, Context, Result};
use layr_objects::{GitObjKind, GitOid, ObjectPool};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
    sync_line_dot_git_with_alternates(
        line_dir,
        dot_git_dir,
        pool,
        branch_name,
        head_oid,
        all_main_refs,
        &[],
    )
}

/// Ensure a line's native `.git/` control directory exists (either directly or linked via
/// `.layr-git/`), pointing `objects/info/alternates` to `pool.git_objects_dir()` plus each
/// existing directory in `extra_alternates`.
pub fn sync_line_dot_git_with_alternates(
    line_dir: &Path,
    dot_git_dir: &Path,
    pool: &ObjectPool,
    branch_name: &str,
    head_oid: Option<&GitOid>,
    all_main_refs: &BTreeMap<String, GitOid>,
    extra_alternates: &[PathBuf],
) -> Result<()> {
    fs::create_dir_all(dot_git_dir.join("objects/info"))?;
    fs::create_dir_all(dot_git_dir.join("refs/heads"))?;
    fs::create_dir_all(dot_git_dir.join("refs/tags"))?;

    // Point alternates directly at the canonical public-only Git object store plus any
    // existing extra alternate object/pack directories.
    let alt_path = dot_git_dir.join("objects/info/alternates");
    let primary = pool.git_objects_dir();
    let mut alt_lines = vec![primary.display().to_string()];
    for extra in extra_alternates {
        if extra.is_dir() && *extra != primary {
            let s = extra.display().to_string();
            if !alt_lines.contains(&s) {
                alt_lines.push(s);
            }
        }
    }
    let alt_content = format!("{}\n", alt_lines.join("\n"));
    fs::write(&alt_path, alt_content)?;

    // Fast git config per ADR-0005 / benchmarks (`core.splitIndex`, `core.checkStat=minimal`).
    let cfg_path = dot_git_dir.join("config");
    if !cfg_path.is_file() {
        let cfg = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tsplitIndex = true\n";
        fs::write(&cfg_path, cfg)?;
    }

    // Track the last OID for which BOTH `git read-tree --reset` AND `git update-index --refresh`
    // completed cleanly. Checking this marker (in addition to `refs/heads/<branch>` and `.git/index`)
    // guarantees that even if `.git/index` was missing and `read-tree` created it before `refresh`
    // failed, a same-OID retry will still re-run full index synchronization.
    let branch_ref = format!("refs/heads/{branch_name}");
    let synced_marker = dot_git_dir.join("layr-index-synced");
    let prev_synced_oid = fs::read_to_string(&synced_marker)
        .ok()
        .map(|s| s.trim().to_string());
    let prev_oid = fs::read_to_string(dot_git_dir.join(&branch_ref))
        .ok()
        .map(|s| s.trim().to_string());

    // Write refs for `Layer("main")` ONLY, deferring `branch_ref` until after `.git/index`
    // sync succeeds so a failed `read-tree --reset` never advances `branch_ref` and a same-OID
    // retry always re-runs index synchronization.
    for (ref_name, oid) in all_main_refs {
        if head_oid.is_some() && ref_name == &branch_ref {
            continue;
        }
        if let Some(rel) = ref_name.strip_prefix("refs/") {
            let rp = dot_git_dir.join("refs").join(rel);
            if let Some(p) = rp.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(&rp, format!("{oid}\n"))?;
        }
    }

    if let Some(oid) = head_oid {
        let rp = dot_git_dir.join(&branch_ref);
        let oid_hex = oid.to_string();
        let index_path = dot_git_dir.join("index");
        let index_exists = index_path.is_file();
        // Ensure symbolic `HEAD` exists so Git recognizes `dot_git_dir` as a valid repository
        // before running `read-tree` / `diff-index`, while deferring the `refs/heads/<branch>`
        // OID write and `layr-index-synced` marker until after `.git/index` sync succeeds.
        fs::write(dot_git_dir.join("HEAD"), format!("ref: {branch_ref}\n"))?;

        // Upgrade preservation: if an existing line already has `refs/heads/<branch> == oid_hex`
        // and `.git/index` exists, but `.git/layr-index-synced` is absent (first run after
        // upgrading from <= v2.0.16), check whether the user has staged index changes before
        // running `read-tree --reset` so we never discard staged changes at an unchanged HEAD.
        let upgrade_same_head =
            prev_oid.as_deref() == Some(oid_hex.as_str()) && prev_synced_oid.is_none() && index_exists;
        let mut preserve_staged_index = false;
        let mut skip_read_tree = false;
        if upgrade_same_head {
            let diff_out = Command::new("git")
                .arg("--git-dir")
                .arg(dot_git_dir)
                .args(["diff-index", "--cached", "--quiet", &oid_hex])
                .output()
                .with_context(|| {
                    format!(
                        "spawn git diff-index --cached --quiet {oid_hex} in {}",
                        dot_git_dir.display()
                    )
                })?;
            match diff_out.status.code() {
                Some(0) => {
                    // Index already matches HEAD with zero staged edits; only stat refresh is needed.
                    skip_read_tree = true;
                }
                Some(1) => {
                    // User has staged changes at unchanged HEAD: preserve `.git/index` intact.
                    preserve_staged_index = true;
                }
                code => {
                    bail!(
                        "git diff-index --cached --quiet {oid_hex} failed in {} (exit {:?}): {}",
                        dot_git_dir.display(),
                        code,
                        String::from_utf8_lossy(&diff_out.stderr).trim()
                    );
                }
            }
        }

        let needs_index_sync = !preserve_staged_index
            && (prev_oid.as_deref() != Some(oid_hex.as_str())
                || prev_synced_oid.as_deref() != Some(oid_hex.as_str())
                || !index_exists);
        if needs_index_sync {
            if let Err(e) = fs::remove_file(&synced_marker) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(e).with_context(|| {
                        format!("remove stale sync marker {}", synced_marker.display())
                    });
                }
            }
            if !skip_read_tree {
                // Reset `.git/index` to the commit tree BEFORE advancing `refs/heads/<branch>`
                // and writing `layr-index-synced`. Fail closed if Git cannot update `.git/index`.
                let rt_out = Command::new("git")
                    .arg("--git-dir")
                    .arg(dot_git_dir)
                    .args(["read-tree", "--reset", &oid_hex])
                    .output()
                    .with_context(|| {
                        format!(
                            "spawn git read-tree --reset {oid_hex} in {}",
                            dot_git_dir.display()
                        )
                    })?;
                if !rt_out.status.success() {
                    bail!(
                        "git read-tree --reset {oid_hex} failed in {} (exit {:?}): {}",
                        dot_git_dir.display(),
                        rt_out.status.code(),
                        String::from_utf8_lossy(&rt_out.stderr).trim()
                    );
                }
            }
            if line_dir != dot_git_dir {
                let ui_out = Command::new("git")
                    .arg("--git-dir")
                    .arg(dot_git_dir)
                    .arg("--work-tree")
                    .arg(line_dir)
                    .args(["update-index", "--refresh"])
                    .output()
                    .with_context(|| {
                        format!(
                            "spawn git update-index --refresh in {}",
                            line_dir.display()
                        )
                    })?;
                // `git update-index --refresh` exits 0 when clean. When tracked files in the
                // working tree have legitimate uncommitted edits, it exits 1 with empty stderr
                // and emits `<path>: needs update` lines on stdout. Any other exit code,
                // non-empty stderr, or unrecognized stdout indicates a real Git error.
                let code = ui_out.status.code();
                let stdout = String::from_utf8_lossy(&ui_out.stdout);
                let stderr = String::from_utf8_lossy(&ui_out.stderr);
                let non_empty_stdout: Vec<&str> = stdout
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                let only_dirty_tracked = code == Some(1)
                    && stderr.trim().is_empty()
                    && !non_empty_stdout.is_empty()
                    && non_empty_stdout
                        .iter()
                        .all(|l| l.ends_with(": needs update"));
                if code != Some(0) && !only_dirty_tracked {
                    bail!(
                        "git update-index --refresh failed in {} (exit {:?}): stderr='{}' stdout='{}'",
                        line_dir.display(),
                        code,
                        stderr.trim(),
                        stdout.trim()
                    );
                }
            }
            fs::write(&synced_marker, format!("{oid_hex}\n"))?;
        }
        if let Some(p) = rp.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&rp, format!("{oid_hex}\n"))?;
        fs::write(dot_git_dir.join("HEAD"), format!("ref: {branch_ref}\n"))?;
    } else {
        fs::write(dot_git_dir.join("HEAD"), format!("ref: refs/heads/{branch_name}\n"))?;
    }

    // If dot_git_dir is outside line_dir (e.g. native cache root for LayrFS mount),
    // expose it inside line_dir via a managed symlink.
    let line_dot_git = line_dir.join(".git");
    if dot_git_dir != line_dot_git && line_dir != dot_git_dir {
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

/// Query the current OID of `remote_ref` on a Git remote via `git ls-remote`.
pub fn git_ls_remote_oid(
    pool: &ObjectPool,
    remote_url: &str,
    remote_ref: &str,
) -> Result<Option<GitOid>> {
    let tmp = make_temp_git_bridge(pool)?;
    let _guard = TempDirGuard(tmp.clone());
    git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)
}

fn git_ls_remote_oid_in_bridge(
    git_dir: &Path,
    remote_url: &str,
    remote_ref: &str,
) -> Result<Option<GitOid>> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["ls-remote", "--refs", remote_url, remote_ref])
        .output()
        .context("spawn git ls-remote")?;
    if !out.status.success() {
        bail!(
            "git ls-remote {remote_url} {remote_ref} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(oid_hex) = parts.next() else { continue };
        let Some(rname) = parts.next() else { continue };
        if rname == remote_ref {
            return Ok(Some(GitOid::from_hex(oid_hex)?));
        }
    }
    Ok(None)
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
    git_push_public_with_lease(pool, remote_url, local_oid, remote_ref, None)
}

/// Push `Layer("main")` canonical Git commits to a Git remote, optionally enforcing an atomic
/// server-side expected-target-OID lease (`--force-with-lease=<remote_ref>:<expected_old_oid>`),
/// a strict fast-forward ancestry check (`git merge-base --is-ancestor`), and a post-push
/// `git ls-remote --exit-code` readback confirming `remote_ref == local_oid`.
pub fn git_push_public_with_lease(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
    expected_old_oid: Option<&GitOid>,
) -> Result<()> {
    git_push_public_with_lease_impl(pool, remote_url, local_oid, remote_ref, expected_old_oid, None)
}

pub(crate) fn git_push_public_with_lease_impl(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
    expected_old_oid: Option<&GitOid>,
    after_precheck: Option<&std::sync::Barrier>,
) -> Result<()> {
    let tmp = make_temp_git_bridge(pool)?;
    let _guard = TempDirGuard(tmp.clone());

    let ref_path = tmp.join(remote_ref);
    if let Some(p) = ref_path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(&ref_path, format!("{local_oid}\n"))?;

    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(&tmp).arg("push");

    if let Some(expected_old) = expected_old_oid {
        // 1. Refuse history rewrites: `expected_old` MUST be an ancestor of `local_oid` before
        //    we ever invoke `--force-with-lease`.
        let anc = Command::new("git")
            .arg("--git-dir")
            .arg(&tmp)
            .args([
                "merge-base",
                "--is-ancestor",
                &expected_old.to_hex(),
                &local_oid.to_hex(),
            ])
            .output()
            .context("spawn git merge-base --is-ancestor")?;
        if !anc.status.success() {
            bail!(
                "refusing leased push of {local_oid} to {remote_ref}: expected base {expected_old} is not an ancestor of {local_oid}"
            );
        }

        // 2. Pre-check remote tip to catch the Git quirk where remote already equals `local_oid`
        //    (so `git push --force-with-lease` exits 0 "up-to-date" without verifying `expected_old`),
        //    and to report a clear expected-vs-actual OID error before pushing.
        let remote_actual = git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)?;
        match remote_actual {
            Some(actual) if actual == *expected_old => {}
            Some(actual) if actual == *local_oid => {
                bail!(
                    "git push lease mismatch on {remote_ref}: expected {expected_old}, actual {actual} (candidate already present on remote); remote untouched"
                );
            }
            Some(actual) => {
                bail!(
                    "git push lease mismatch on {remote_ref}: expected {expected_old}, actual {actual}; remote untouched"
                );
            }
            None => {
                bail!(
                    "git push lease mismatch on {remote_ref}: expected {expected_old}, actual <missing>; remote untouched"
                );
            }
        }

        if let Some(barrier) = after_precheck {
            barrier.wait();
        }

        // 3. Enforce the atomic server-side compare-and-swap inside `receive-pack`'s ref transaction,
        //    and pass `--porcelain` so we can distinguish an actual update installed by this push
        //    from `=` ("up to date" — already installed concurrently after pre-check!).
        cmd.arg("--porcelain");
        cmd.arg(format!("--force-with-lease={remote_ref}:{expected_old}"));
    }

    let status = cmd
        .args([remote_url, &format!("{local_oid}:{remote_ref}")])
        .output()
        .context("spawn git push")?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
        if let Some(expected_old) = expected_old_oid {
            let actual_desc = match git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref) {
                Ok(Some(a)) => a.to_hex(),
                Ok(None) => "<missing>".to_string(),
                Err(_) => "<unknown>".to_string(),
            };
            bail!(
                "git push lease rejected on {remote_ref}: expected {expected_old}, actual {actual_desc} ({stderr})"
            );
        }
        bail!("git push to {remote_url} failed: {stderr}");
    }

    if let Some(expected_old) = expected_old_oid {
        // 4. Inspect `--porcelain` ref status when `expected_old != local_oid`: if `git push`
        //    reported `=` (up-to-date), another pusher installed `local_oid` between our
        //    `ls-remote` pre-check and `receive-pack`, so this push did NOT install it.
        if expected_old != local_oid {
            let porcelain = String::from_utf8_lossy(&status.stdout);
            for line in porcelain.lines() {
                if line.starts_with('=') && line.contains(remote_ref) {
                    bail!(
                        "git push lease mismatch on {remote_ref}: expected {expected_old}, actual {local_oid} (candidate already installed concurrently; remote was up-to-date)"
                    );
                }
            }
        }
        // 5. Read back the remote ref and verify the installed OID equals `local_oid`.
        let installed = git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)?;
        if installed.as_ref() != Some(local_oid) {
            bail!(
                "git push readback mismatch on {remote_ref}: expected installed {local_oid}, actual {}",
                installed
                    .map(|o| o.to_hex())
                    .unwrap_or_else(|| "<missing>".to_string())
            );
        }
    }
    Ok(())
}

/// Replace `remote_ref` on a Git remote with `local_oid`, also when it is not a fast-forward.
/// The update applies only while the remote ref still points at `expected_old_oid`
/// (`None` = the ref must not exist yet). The installed OID is read back after the push.
pub fn git_push_public_replace(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
    expected_old_oid: Option<&GitOid>,
) -> Result<()> {
    let tmp = make_temp_git_bridge(pool)?;
    let _guard = TempDirGuard(tmp.clone());
    let ref_path = tmp.join(remote_ref);
    if let Some(p) = ref_path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(&ref_path, format!("{local_oid}\n"))?;
    let lease = match expected_old_oid {
        Some(old) => format!("--force-with-lease={remote_ref}:{old}"),
        None => format!("--force-with-lease={remote_ref}:"),
    };
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(&tmp)
        .args(["push", &lease, remote_url, &format!("{local_oid}:{remote_ref}")])
        .output()
        .context("spawn git push")?;
    if !out.status.success() {
        bail!(
            "git push to {remote_url} {remote_ref} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let installed = git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)?;
    if installed.as_ref() != Some(local_oid) {
        bail!(
            "git push readback mismatch on {remote_ref}: expected installed {local_oid}, actual {}",
            installed.map(|o| o.to_hex()).unwrap_or_else(|| "<missing>".to_string())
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

    let mut oids = Vec::new();
    for line in String::from_utf8_lossy(&rev_list.stdout).lines() {
        let Some(hex_oid) = line.split_whitespace().next() else { continue };
        oids.push(GitOid::from_hex(hex_oid)?);
    }
    import_git_objects_batch(git_dir, pool, &oids)
}

/// Import a batch of canonical Git objects from `git_dir` into `pool` using a single
/// `git cat-file --batch` pipe. Deduplicates OIDs, skips objects already present in `pool`,
/// and ignores `<oid> missing` responses gracefully.
pub fn import_git_objects_batch(
    git_dir: &Path,
    pool: &ObjectPool,
    oids: &[GitOid],
) -> Result<Vec<GitOid>> {
    let mut seen = HashSet::with_capacity(oids.len());
    let mut missing = Vec::new();
    for &oid in oids {
        if seen.insert(oid) && !pool.has_git(&oid) {
            missing.push(oid);
        }
    }
    if missing.is_empty() {
        return Ok(Vec::new());
    }

    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn git cat-file --batch")?;

    let mut stdin = child.stdin.take().context("take git cat-file stdin")?;
    let stdout = child.stdout.take().context("take git cat-file stdout")?;
    let mut stderr = child.stderr.take().context("take git cat-file stderr")?;

    let writer_handle = std::thread::spawn(move || -> std::io::Result<()> {
        let mut w = BufWriter::new(&mut stdin);
        for oid in missing {
            writeln!(w, "{oid}")?;
        }
        w.flush()?;
        Ok(())
    });

    let stderr_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut err_buf = Vec::new();
        let _ = stderr.read_to_end(&mut err_buf);
        err_buf
    });

    let mut reader = BufReader::new(stdout);
    let mut header = String::new();
    let mut imported = Vec::new();
    let mut batch: Vec<(GitOid, GitObjKind, Vec<u8>)> = Vec::with_capacity(256);
    let mut batch_bytes: usize = 0;
    const MAX_BATCH_ITEMS: usize = 256;
    const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;
    let mut parse_err: Option<anyhow::Error> = None;

    let flush_batch = |batch: &mut Vec<(GitOid, GitObjKind, Vec<u8>)>,
                       batch_bytes: &mut usize,
                       imported: &mut Vec<GitOid>|
     -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        batch.par_iter().try_for_each(|(oid, kind, data)| -> Result<()> {
            let stored = pool.put_git_object(*kind, data)?;
            if stored != *oid {
                bail!("canonical Git SHA mismatch on import: git={oid}, layr={stored}");
            }
            Ok(())
        })?;
        imported.extend(batch.iter().map(|(oid, _, _)| *oid));
        batch.clear();
        *batch_bytes = 0;
        Ok(())
    };

    loop {
        header.clear();
        let n = match reader.read_line(&mut header) {
            Ok(n) => n,
            Err(e) => {
                parse_err = Some(anyhow::Error::from(e).context("read git cat-file --batch header"));
                break;
            }
        };
        if n == 0 {
            break;
        }
        let line = header.trim_end_matches(&['\r', '\n'][..]);
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 2 && parts[1] == "missing" {
            continue;
        }
        if parts.len() < 3 {
            parse_err = Some(anyhow!("unexpected git cat-file --batch header: '{line}'"));
            break;
        }
        let oid = match GitOid::from_hex(parts[0]) {
            Ok(o) => o,
            Err(e) => {
                parse_err = Some(e);
                break;
            }
        };
        let kind_str = parts[1];
        let size: usize = match parts[2].parse() {
            Ok(s) => s,
            Err(e) => {
                parse_err = Some(
                    anyhow::Error::from(e)
                        .context(format!("parse size in git cat-file --batch header: '{line}'")),
                );
                break;
            }
        };
        let mut obj_buf = vec![0u8; size];
        if let Err(e) = reader.read_exact(&mut obj_buf) {
            parse_err =
                Some(anyhow::Error::from(e).context(format!("read {size} bytes for git object {oid}")));
            break;
        }
        let mut nl = [0u8; 1];
        if let Err(e) = reader.read_exact(&mut nl) {
            parse_err = Some(
                anyhow::Error::from(e).context(format!("read trailing newline after git object {oid}")),
            );
            break;
        }
        let Ok(kind) = GitObjKind::from_str(kind_str) else {
            continue;
        };
        batch_bytes = batch_bytes.saturating_add(size);
        batch.push((oid, kind, obj_buf));
        if batch.len() >= MAX_BATCH_ITEMS || batch_bytes >= MAX_BATCH_BYTES {
            if let Err(e) = flush_batch(&mut batch, &mut batch_bytes, &mut imported) {
                parse_err = Some(e);
                break;
            }
        }
    }

    if parse_err.is_none() {
        if let Err(e) = flush_batch(&mut batch, &mut batch_bytes, &mut imported) {
            parse_err = Some(e);
        }
    }

    drop(reader);
    let status = child.wait().context("wait git cat-file --batch")?;
    let writer_res = writer_handle.join();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    if let Some(err) = parse_err {
        return Err(err);
    }
    if !status.success() {
        bail!(
            "git cat-file --batch failed: {}",
            String::from_utf8_lossy(&stderr_bytes).trim()
        );
    }
    match writer_res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            return Err(anyhow::Error::from(e).context("write to git cat-file --batch stdin"));
        }
        Err(_) => bail!("git cat-file --batch stdin writer thread panicked"),
    }

    Ok(imported)
}

/// Collect the commit OID plus all tree and blob OIDs of a single commit snapshot
/// (skipping `160000` `commit` submodule entries).
pub fn collect_snapshot_objects(git_dir: &Path, commit_hex: &str) -> Result<Vec<GitOid>> {
    let commit_out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", &format!("{commit_hex}^{{commit}}")])
        .output()
        .context("git rev-parse commit")?;
    if !commit_out.status.success() {
        bail!(
            "git rev-parse {commit_hex}^{{commit}} failed: {}",
            String::from_utf8_lossy(&commit_out.stderr).trim()
        );
    }
    let commit_oid = GitOid::from_hex(std::str::from_utf8(&commit_out.stdout)?)?;

    let tree_out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", &format!("{commit_oid}^{{tree}}")])
        .output()
        .context("git rev-parse tree")?;
    if !tree_out.status.success() {
        bail!(
            "git rev-parse {commit_oid}^{{tree}} failed: {}",
            String::from_utf8_lossy(&tree_out.stderr).trim()
        );
    }
    let root_tree_oid = GitOid::from_hex(std::str::from_utf8(&tree_out.stdout)?)?;

    let ls_tree = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["ls-tree", "-r", "-t", "-z", &root_tree_oid.to_hex()])
        .output()
        .context("git ls-tree -r -t -z")?;
    if !ls_tree.status.success() {
        bail!(
            "git ls-tree failed: {}",
            String::from_utf8_lossy(&ls_tree.stderr).trim()
        );
    }

    let mut seen = HashSet::new();
    let mut oids = Vec::new();
    if seen.insert(commit_oid) {
        oids.push(commit_oid);
    }
    if seen.insert(root_tree_oid) {
        oids.push(root_tree_oid);
    }

    for entry in ls_tree.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let meta = match entry.iter().position(|&b| b == b'\t') {
            Some(pos) => &entry[..pos],
            None => entry,
        };
        let meta_str = std::str::from_utf8(meta).context("utf8 in git ls-tree metadata")?;
        let mut parts = meta_str.split_whitespace();
        let Some(mode) = parts.next() else { continue };
        let Some(obj_type) = parts.next() else { continue };
        let Some(oid_hex) = parts.next() else { continue };
        if mode == "160000" || obj_type == "commit" {
            continue;
        }
        let oid = GitOid::from_hex(oid_hex)?;
        if seen.insert(oid) {
            oids.push(oid);
        }
    }

    Ok(oids)
}

/// Collect up to `max_commits` commit OIDs reachable from `tips` (commits only).
pub fn collect_commit_history(
    git_dir: &Path,
    tips: &[String],
    max_commits: usize,
) -> Result<Vec<GitOid>> {
    if tips.is_empty() || max_commits == 0 {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(git_dir)
        .arg("rev-list")
        .arg(format!("--max-count={max_commits}"));
    for tip in tips {
        cmd.arg(tip);
    }
    cmd.arg("--");

    let out = cmd.output().context("git rev-list --max-count")?;
    if !out.status.success() {
        bail!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    let mut seen = HashSet::new();
    let mut oids = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let hex = line.trim();
        if hex.is_empty() {
            continue;
        }
        let oid = GitOid::from_hex(hex)?;
        if seen.insert(oid) {
            oids.push(oid);
        }
    }
    Ok(oids)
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
