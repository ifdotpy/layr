//! Canonical Git interoperability for `Layer("main")` (ADR-0003, ADR-0005).
//!
//! New projects share refs in common.git and keep one registered HEAD and
//! index per line. Legacy projects use standalone mirrors. Both read main
//! objects from the canonical pool through objects/info/alternates.

use anyhow::{Context, Result, anyhow, bail};
use layr_objects::fsutil::write_file_atomic;
use layr_objects::{GitHashAlgo, GitObjKind, GitOid, ObjectPool};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Closed set of read-only local Git subcommands permitted outside `layr-core`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalGitSubcmd {
    RevList,
    RevParse,
    Status,
    CheckRefFormat,
    Version,
    LsTree,
    Diff,
    LsFiles,
}

impl LocalGitSubcmd {
    const fn arg(self) -> &'static str {
        match self {
            Self::RevList => "rev-list",
            Self::RevParse => "rev-parse",
            Self::Status => "status",
            Self::CheckRefFormat => "check-ref-format",
            Self::Version => "--version",
            Self::LsTree => "ls-tree",
            Self::Diff => "diff",
            Self::LsFiles => "ls-files",
        }
    }
}

pub(crate) fn clean_git_cmd() -> Command {
    #[expect(clippy::disallowed_methods)]
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false"]);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd
}

/// Spawn a clean local-only Git inspection command (cannot invoke `fetch`, `push`, `ls-remote`).
pub fn local_git_cmd(dir: Option<&Path>, sub: LocalGitSubcmd) -> Command {
    let mut cmd = clean_git_cmd();
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.arg(sub.arg());
    cmd
}

fn git_in(git_dir: &Path) -> Command {
    #[expect(clippy::disallowed_methods)]
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(git_dir);
    cmd
}

fn git_net_cmd(git_dir: &Path, op: layr_objects::cost::NetOp, remote_url: &str) -> Command {
    if is_network_git_url(remote_url) {
        layr_objects::cost::record_net_subprocess(op, remote_url.len() as u64, 0);
    }
    git_in(git_dir)
}

fn rev_parse_oid(git_dir: &Path, spec: &str, label: &str) -> Result<GitOid> {
    let out = git_in(git_dir).args(["rev-parse", "--verify", spec]).output().with_context(|| format!("git rev-parse {label}"))?;
    if !out.status.success() {
        bail!("git rev-parse {spec} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    GitOid::from_hex(std::str::from_utf8(&out.stdout)?)
}

pub(crate) const INDEX_SYNCED_MARKER: &str = "layr-index-synced";
pub(crate) const INDEX_VERIFIED_MARKER: &str = "layr-index-verified";

pub const FSMONITOR_OFFLINE_NOTICE: &str =
    "layr: the LayrFS host did not answer or does not track files open for writing; Git checks every file";

static LAYR_EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn set_layr_exe(exe: PathBuf) {
    let _ = LAYR_EXE.set(exe);
}

pub fn live_fsmonitor_hook(exe: &Path, home: &Path, project: &str, line: &str) -> Result<String> {
    let sh = |w: &str| format!("'{}'", w.replace('\'', "'\\''"));
    Ok(format!(
        "{} --home {} --project {} --line {} git fsmonitor",
        sh(exe.to_str().context("layr binary path is not UTF-8")?),
        sh(home.to_str().context("Layr home path is not UTF-8")?),
        sh(project),
        sh(line)
    ))
}

pub(crate) fn current_live_fsmonitor_hook(home: &Path, project: &str, line: &str) -> Option<String> {
    LAYR_EXE.get().and_then(|exe| live_fsmonitor_hook(exe, home, project, line).ok())
}

pub(crate) fn with_fsmonitor_hook<'a>(cmd: &'a mut Command, hook: &str) -> &'a mut Command {
    cmd.args(["-c", "core.fsmonitorHookVersion=2", "-c", "fsmonitor.allowRemote=true"])
        .arg("-c")
        .arg(format!("core.fsmonitor={hook}"))
}

pub(crate) fn quote_git_config_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 2);
    out.push('"');
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Full `config.worktree` body for a live LayrFS line.
pub(crate) fn live_worktree_config(hook: &str) -> String {
    format!(
        "[core]\n\tfsmonitor = {}\n\tfsmonitorHookVersion = 2\n\tuntrackedCache = true\n[fsmonitor]\n\tallowRemote = true\n",
        quote_git_config_value(hook)
    )
}

/// Mark every `.git/index` entry valid for Git's fsmonitor (`core.fsmonitor` must be set), except
/// the entries at or under a path `written` returns. Use it only when the working tree equals
/// the index, as on a new LayrFS line whose files are its head tree: Git then checks just the
/// paths the hook reports, instead of every file. `written` runs after the marking and must list
/// each path written since the volume began serving the line, so a write that came before the
/// hook's token is never trusted.
///
/// Returns `Ok(None)` when the entries are marked, and `Ok(Some(reason))` when they are not: the
/// marking failed, or `written` failed and every mark was taken back. Git then checks every file
/// once. `Err` means a mark could not be taken back, so the index may trust a changed file.
pub fn mark_index_fsmonitor_valid(
    worktree: &Path,
    git_dir: &Path,
    hook: &str,
    written: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Option<String>> {
    let run = |args: &[&str], stdin: &[u8]| -> Result<Vec<u8>> {
        // Only priming may run the hook we just built. Never enable an arbitrary configured hook.
        let mut child = clean_git_cmd();
        with_fsmonitor_hook(&mut child, hook);
        let mut child = child
            .current_dir(worktree)
            .arg("--git-dir")
            .arg(git_dir)
            .arg("--work-tree")
            .arg(worktree)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawn git {}", args.join(" ")))?;
        // Feed stdin from another thread: Git may fill its stderr pipe before reading all input.
        let mut input = child.stdin.take().context("git stdin")?;
        let out = std::thread::scope(|sc| {
            let writer = sc.spawn(move || input.write_all(stdin));
            let out = child.wait_with_output();
            (writer.join(), out)
        });
        let (written, out) = (out.0, out.1?);
        // Git's own error explains a write that failed because Git stopped reading.
        if out.status.success() {
            written.map_err(|_| anyhow!("git stdin writer panicked"))?.context("write git stdin")?;
        }
        if !out.status.success() {
            bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    };
    let unmark = |paths: &[u8]| run(&["update-index", "-z", "--no-fsmonitor-valid", "--stdin"], paths).map(drop);
    let entries = match run(&["ls-files", "-z"], b"") {
        Ok(e) => e,
        Err(e) => return Ok(Some(format!("{e:#}"))),
    };
    // `update-index` writes the index whole or not at all, so a failure here leaves no mark.
    if let Err(e) = run(&["update-index", "-z", "--fsmonitor-valid", "--stdin"], &entries) {
        return Ok(Some(format!("{e:#}")));
    }
    let written = match written() {
        Ok(w) => w,
        Err(e) => {
            unmark(&entries).with_context(|| format!("{e:#}; taking back the fsmonitor marks also failed"))?;
            return Ok(Some(format!("{e:#}")));
        }
    };
    let stale: Vec<&[u8]> = entries
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .filter(|p| {
            written.iter().any(|w| {
                let w = w.trim_matches('/').as_bytes();
                w.is_empty() || p.starts_with(w) && (p.len() == w.len() || p[w.len()] == b'/')
            })
        })
        .collect();
    if !stale.is_empty()
        && let Err(e) = unmark(&stale.join(&0u8))
    {
        unmark(&entries).with_context(|| format!("{e:#}; taking back the fsmonitor marks also failed"))?;
        return Ok(Some(format!("{e:#}")));
    }
    Ok(None)
}

pub(crate) fn clean_git_in(dot_git_dir: &Path) -> Command {
    let mut cmd = clean_git_cmd();
    cmd.current_dir(dot_git_dir).arg("--no-replace-objects").arg("--git-dir").arg(dot_git_dir);
    cmd
}

/// Detect `extensions.objectFormat` from `<git_dir>/config` (or its `commondir/config`).
/// Fails closed on unreadable/corrupt config or unknown `objectFormat`, falling back to
/// `git rev-parse --show-object-format` for complex configs (`[include]`, escapes, BOM).
pub(crate) fn detect_git_hash_algo_from_config(git_dir: &Path) -> Result<GitHashAlgo> {
    let common = resolve_commondir(git_dir).ok_or_else(|| anyhow!("cannot resolve Git commondir for {}", git_dir.display()))?;
    let cfg_path = common.join("config");
    let raw = fs::read_to_string(&cfg_path).with_context(|| format!("read Git config {}", cfg_path.display()))?;
    let mut algo = GitHashAlgo::Sha1;
    let mut unknown: Option<String> = None;
    let ok = crate::git_remotes::scan_simple_git_config(&raw, |sec, key, val| {
        if sec == "extensions" && key == "objectformat" {
            let Some(stripped) = val.and_then(crate::git_remotes::strip_git_cfg_val) else {
                return false;
            };
            match GitHashAlgo::from_str_opt(&stripped) {
                Some(a) => algo = a,
                None => {
                    unknown = Some(stripped);
                    return false;
                }
            }
        }
        true
    });
    if let Some(bad) = unknown {
        bail!("unsupported Git extensions.objectFormat '{bad}' in {}", cfg_path.display());
    }
    if ok {
        return Ok(algo);
    }
    let out = clean_git_in(git_dir)
        .args(["rev-parse", "--show-object-format"])
        .output()
        .with_context(|| format!("git rev-parse --show-object-format in {}", git_dir.display()))?;
    if !out.status.success() {
        bail!("failed to detect Git objectFormat in {}: {}", git_dir.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let fmt = String::from_utf8_lossy(&out.stdout);
    GitHashAlgo::from_str_opt(fmt.trim())
        .ok_or_else(|| anyhow!("unsupported Git objectFormat '{}' in {}", fmt.trim(), git_dir.display()))
}

/// Update `extensions.objectFormat` in a Git INI config string so on-disk config always matches
/// `algo` (`Sha256` writes `objectFormat = sha256` under `[extensions]`; `Sha1` removes it).
pub(crate) fn set_git_config_object_format(raw: &str, algo: GitHashAlgo) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    let mut in_ext = false;
    let mut inserted = false;
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if in_ext && algo == GitHashAlgo::Sha256 && !inserted {
                out.push_str("\tobjectFormat = sha256\n");
                inserted = true;
            }
            in_ext = inner.trim().eq_ignore_ascii_case("extensions");
            out.push_str(line);
            continue;
        }
        if in_ext
            && !trimmed.is_empty()
            && !trimmed.starts_with(['#', ';'])
            && trimmed.split_once('=').map_or(trimmed, |(k, _)| k).trim().eq_ignore_ascii_case("objectformat")
        {
            continue;
        }
        out.push_str(line);
    }
    if algo == GitHashAlgo::Sha256 && !inserted {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !in_ext {
            out.push_str("[extensions]\n");
        }
        out.push_str("\tobjectFormat = sha256\n");
    }
    out
}

fn resolve_commondir(dot_git_dir: &Path) -> Option<PathBuf> {
    match fs::read_to_string(dot_git_dir.join("commondir")) {
        Ok(raw) => {
            let rel = raw.trim();
            (!rel.is_empty()).then(|| dot_git_dir.join(rel))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Some(dot_git_dir.to_path_buf()),
        Err(_) => None,
    }
}

fn packed_ref_entries(raw: &str) -> impl Iterator<Item = (&str, &str)> {
    raw.lines().filter(|l| !l.starts_with('#') && !l.starts_with('^')).filter_map(|l| l.split_once(' '))
}

/// Fast pure-Rust resolution for `HEAD` and plain `refs/...` in loose files and `packed-refs`,
/// avoiding spawning `git rev-parse` on every hot-path check. Returns `None` if unborn, exotic
/// (reftable, per-worktree ref, unreadable file), or zero OID so callers fall back to Git.
fn resolve_loose_or_packed_ref(dot_git_dir: &Path, ref_name: &str) -> Option<String> {
    let common = resolve_commondir(dot_git_dir)?;
    if common.join("reftable").exists() || dot_git_dir.join("reftable").exists() {
        return None;
    }
    let mut cur = ref_name.to_owned();
    for _ in 0..8 {
        if cur != "HEAD"
            && (validate_strict_git_ref_name(&cur).is_err()
                || ["refs/worktree/", "refs/bisect/", "refs/rewritten/"].iter().any(|p| cur.starts_with(p)))
        {
            return None;
        }
        let path = if cur == "HEAD" { dot_git_dir } else { common.as_path() }.join(&cur);
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let trimmed = raw.trim();
                if let Some(target) = trimmed.strip_prefix("ref:") {
                    cur = target.trim().to_owned();
                    continue;
                }
                return (trimmed.len() == 40 || trimmed.len() == 64)
                    .then(|| GitOid::from_hex(trimmed).ok())
                    .flatten()
                    .filter(|o| !o.is_zero())
                    .map(|o| o.to_hex());
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory) => {}
            Err(_) => return None,
        }
        if cur == "HEAD" {
            return None;
        }
        let packed = fs::read_to_string(common.join("packed-refs")).ok()?;
        for (oid, name) in packed_ref_entries(&packed) {
            if name == cur
                && (oid.len() == 40 || oid.len() == 64)
                && let Ok(parsed) = GitOid::from_hex(oid)
                && !parsed.is_zero()
            {
                return Some(parsed.to_hex());
            }
        }
        return None;
    }
    None
}

pub(crate) fn list_loose_and_packed_refs(common: &Path, prefix: &str) -> Option<Vec<String>> {
    if common.join("reftable").exists() {
        return None;
    }
    let mut out = HashSet::new();
    let root = common.join(prefix);
    match fs::read_dir(&root) {
        Ok(rd) => {
            let mut stack = vec![(rd, prefix.to_owned())];
            while let Some((rd, pfx)) = stack.pop() {
                for ent in rd {
                    let ent = ent.ok()?;
                    let name = ent.file_name().into_string().ok()?;
                    if name.ends_with(".lock") {
                        return None;
                    }
                    let ft = ent.file_type().ok()?;
                    let full = format!("{pfx}/{name}");
                    if ft.is_dir() {
                        stack.push((fs::read_dir(ent.path()).ok()?, full));
                    } else if ft.is_file() {
                        out.insert(full);
                    } else {
                        return None;
                    }
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    match fs::read_to_string(common.join("packed-refs")) {
        Ok(raw) => {
            for (_, name) in packed_ref_entries(&raw) {
                if name == prefix || name.starts_with(&format!("{prefix}/")) {
                    out.insert(name.to_owned());
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    Some(out.into_iter().collect())
}

pub(crate) fn resolve_git_ref_oid(dot_git_dir: &Path, ref_name: &str) -> Option<String> {
    if let Some(oid) = resolve_loose_or_packed_ref(dot_git_dir, ref_name) {
        return Some(oid);
    }
    let out = clean_git_in(dot_git_dir).args(["rev-parse", "--verify", "-q", ref_name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Resolve `HEAD` in `dot_git_dir`, returning `Ok(None)` only for an absent or unborn `HEAD`,
/// and failing closed on unreadable/corrupt `HEAD` or Git execution errors. When `pool` is given
/// and `db` confirms the OID is a recorded Git commit whose object exists in `pool` (or `pool`
/// decodes it as a commit), avoids spawning `git rev-parse`.
pub(crate) fn resolve_git_head_checked(
    dot_git_dir: &Path,
    pool: Option<&ObjectPool>,
    db: Option<&crate::db::ProjectDb>,
) -> Result<Option<String>> {
    let head_path = dot_git_dir.join("HEAD");
    let raw = match fs::read_to_string(&head_path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", head_path.display())),
    };
    let alt_ok = dot_git_dir.join("objects/info/alternates").is_file()
        || resolve_commondir(dot_git_dir).is_some_and(|c| c.join("objects/info/alternates").is_file());
    if alt_ok
        && let Some(pool) = pool
        && let Some(oid_hex) = resolve_loose_or_packed_ref(dot_git_dir, "HEAD")
        && let Ok(oid) = GitOid::from_hex(&oid_hex)
        && pool.get_git_commit(&oid).is_ok()
    {
        let _ = db;
        return Ok(Some(oid_hex));
    }
    let out = clean_git_in(dot_git_dir)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .with_context(|| format!("failed to inspect Git HEAD in {}", dot_git_dir.display()))?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if GitOid::from_hex(&s).is_ok() {
            return Ok(Some(s));
        }
        bail!("invalid Git HEAD OID '{s}' in {}", dot_git_dir.display());
    }
    if let Some(target) = raw.trim().strip_prefix("ref:") {
        let target = target.trim();
        let common = dot_git_dir.join("../..");
        let dot_git_dir = if dot_git_dir.join("commondir").exists() { &common } else { dot_git_dir };
        let in_packed = match fs::read_to_string(dot_git_dir.join("packed-refs")) {
            Ok(p) => p.lines().any(|l| l.split_whitespace().nth(1) == Some(target)),
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(e).with_context(|| format!("cannot read packed-refs in {}", dot_git_dir.display())),
        };
        if validate_strict_git_ref_name(target).is_ok() && !dot_git_dir.join(target).try_exists()? && !in_packed {
            return Ok(None);
        }
    }
    bail!("cannot resolve Git HEAD in {}: {}", dot_git_dir.display(), String::from_utf8_lossy(&out.stderr).trim());
}

pub(crate) fn is_expected_detached_branch(dot_git_dir: &Path, branch_ref: &str) -> bool {
    if dot_git_dir.join("commondir").exists() {
        return fs::read_to_string(dot_git_dir.join("layr-detached")).is_ok_and(|s| s == branch_ref);
    }
    validate_strict_git_ref_name(branch_ref).is_err() || dot_git_dir.join(branch_ref).symlink_metadata().is_ok_and(|m| m.is_dir())
}

/// Read `<dot_git_dir>/layr-index-synced`, failing closed on unreadable, zero, or malformed content.
pub(crate) fn read_synced_index_head_checked(dot_git_dir: &Path) -> Result<Option<String>> {
    let path = dot_git_dir.join(INDEX_SYNCED_MARKER);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            let oid = GitOid::from_hex(trimmed)
                .ok()
                .filter(|o| !o.is_zero())
                .ok_or_else(|| anyhow!("corrupt {} in {}", INDEX_SYNCED_MARKER, dot_git_dir.display()))?;
            Ok(Some(oid.to_hex()))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Read the optional persisted verified index hash from sibling `<dot_git_dir>/layr-index-verified`
/// (kept separate from `layr-index-synced` for strict backwards compatibility with older binaries).
pub(crate) fn read_verified_index_sha(dot_git_dir: &Path, head_oid: &str) -> Option<GitOid> {
    let raw = fs::read_to_string(dot_git_dir.join(INDEX_VERIFIED_MARKER)).ok()?;
    let mut parts = raw.split_whitespace();
    let (h, sha, None) = (parts.next()?, parts.next()?, parts.next()) else {
        return None;
    };
    (h == head_oid).then(|| GitOid::from_hex(sha).ok()).flatten()
}

/// Path-safety validation for Layr ref names stored in SQLite or synced over the wire.
/// Forbids traversal (`.`/`..` segments, `\`, `//`, leading/trailing `/`, control chars) while
/// staying compatible with v2.6.4 names (`env/prod`, `release-candidate`, `fix:login`, `wip...`).
pub fn validate_git_ref_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains('\\')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        || name.split('/').any(|s| s.is_empty() || s == "." || s == "..")
    {
        bail!("invalid Git ref name '{name}'");
    }
    Ok(())
}

/// Strict `git check-ref-format` validation for refspecs passed to `git push` (blocks `:` refspec
/// injection, `..`, and Git metachars) and refs mirrored into `.git/refs/`.
pub fn validate_strict_git_ref_name(name: &str) -> Result<()> {
    let Some(rest) = name.strip_prefix("refs/") else {
        bail!("invalid Git ref name '{name}': must start with 'refs/'");
    };
    validate_git_ref_name(name)?;
    if name.ends_with('.')
        || name.contains("..")
        || name.contains("@{")
        || name.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'['))
        || rest.split('/').any(|s| s.starts_with('.') || s.ends_with(".lock"))
    {
        bail!("invalid Git ref name '{name}'");
    }
    Ok(())
}

fn update_branch_ref_cas(dot_git_dir: &Path, ref_name: &str, new_oid: &str, expected_old: Option<&str>) -> Result<()> {
    if ref_name != "HEAD" {
        validate_strict_git_ref_name(ref_name)?;
    }
    let mut cur = dot_git_dir.to_path_buf();
    for seg in ref_name.split('/') {
        cur.push(seg);
        if cur.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            bail!("refusing to write ref '{ref_name}' through symlink '{}'", cur.display());
        }
    }
    let mut cmd = clean_git_in(dot_git_dir);
    cmd.args(["-c", "core.hooksPath=/dev/null", "update-ref", "--no-deref", ref_name, new_oid]);
    if ref_name != "HEAD" || expected_old.is_some() {
        let zero = GitOid::from_hex(new_oid).map_or(GitHashAlgo::Sha1, |o| o.algo()).zero();
        cmd.arg(expected_old.map(str::to_string).unwrap_or_else(|| zero.to_string()));
    }
    let out = cmd.output().with_context(|| format!("spawn git update-ref {ref_name} in {}", dot_git_dir.display()))?;
    if !out.status.success() {
        bail!(
            "git update-ref {ref_name} failed in {} (concurrent native Git update?): {}",
            dot_git_dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

pub fn write_git_ref_checked(dot_git_dir: &Path, ref_name: &str, oid_hex: &str) -> Result<()> {
    write_ref(dot_git_dir, ref_name, oid_hex, false)
}

fn write_ref(dot_git_dir: &Path, ref_name: &str, oid_hex: &str, mirror: bool) -> Result<()> {
    if !ref_name.starts_with("refs/") {
        bail!("invalid Git ref name '{ref_name}': must start with 'refs/'");
    }
    validate_git_ref_name(ref_name)?;
    let mut cur = dot_git_dir.to_path_buf();
    let parts: Vec<&str> = ref_name.split('/').collect();
    for seg in &parts[..parts.len() - 1] {
        cur.push(seg);
        match cur.symlink_metadata() {
            Ok(m) if mirror && m.is_file() => return Ok(()),
            Ok(m) if !m.is_dir() => bail!("refusing to write ref '{ref_name}' through '{}'", cur.display()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => fs::create_dir(&cur)?,
            Err(e) => return Err(e.into()),
        }
    }
    cur.push(parts[parts.len() - 1]);
    if let Ok(m) = cur.symlink_metadata() {
        if m.is_symlink() {
            bail!("refusing to write ref '{ref_name}' through symlink '{}'", cur.display());
        }
        if mirror && m.is_dir() {
            return Ok(());
        }
    }
    fs::write(&cur, format!("{oid_hex}\n"))?;
    Ok(())
}

pub(crate) fn write_alternates_atomic(alt_path: &Path, body: &str) -> Result<()> {
    if alt_path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        bail!("refusing to write through symlinked Git alternates '{}'", alt_path.display());
    }
    write_file_atomic(alt_path, body.as_bytes(), "alt", None, false)
}

/// Ensure a line's native `.git/` control directory exists (either directly or linked via
/// `.layr-git/`), pointing `objects/info/alternates` to `pool.git_objects_dir()` plus each
/// existing directory in `extra_alternates`.
#[cfg(test)]
pub(crate) fn sync_line_dot_git_with_alternates(
    line_dir: &Path,
    dot_git_dir: &Path,
    pool: &ObjectPool,
    branch_name: &str,
    head_oid: Option<&GitOid>,
    all_main_refs: &BTreeMap<String, GitOid>,
    extra_alternates: &[PathBuf],
) -> Result<()> {
    sync_line_dot_git_cas(line_dir, dot_git_dir, pool, branch_name, head_oid, all_main_refs, extra_alternates, None)
}

pub(crate) fn sync_line_dot_git_cas(
    line_dir: &Path,
    dot_git_dir: &Path,
    pool: &ObjectPool,
    branch_name: &str,
    head_oid: Option<&GitOid>,
    all_main_refs: &BTreeMap<String, GitOid>,
    extra_alternates: &[PathBuf],
    new_tree_hint: Option<GitOid>,
) -> Result<()> {
    fs::create_dir_all(dot_git_dir.join("objects/info"))?;
    fs::create_dir_all(dot_git_dir.join("refs/heads"))?;
    fs::create_dir_all(dot_git_dir.join("refs/tags"))?;

    // Point alternates directly at the canonical public-only Git object store plus any
    // existing extra alternate object/pack directories.
    let algo = match head_oid.map(GitOid::algo).or_else(|| all_main_refs.values().next().map(GitOid::algo)) {
        Some(a) => a,
        None if dot_git_dir.join("config").is_file() || dot_git_dir.join("commondir").is_file() => {
            detect_git_hash_algo_from_config(dot_git_dir)?
        }
        None => GitHashAlgo::Sha1,
    };
    let alt_path = dot_git_dir.join("objects/info/alternates");
    let primary = pool.git_objects_dir_for(algo);
    let mut alt_lines = vec![primary.display().to_string()];
    for extra in extra_alternates {
        if extra.is_dir() && *extra != primary {
            crate::repo::push_unique(&mut alt_lines, [extra.display().to_string()]);
        }
    }
    let alt_content = format!("{}\n", alt_lines.join("\n"));
    write_alternates_atomic(&alt_path, &alt_content)?;

    // Fast git config per ADR-0005 / benchmarks (`core.splitIndex`, `core.checkStat=minimal`).
    let cfg_path = dot_git_dir.join("config");
    if !cfg_path.is_file() {
        let cfg = match algo {
            GitHashAlgo::Sha1 => {
                "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tsplitIndex = true\n"
            }
            GitHashAlgo::Sha256 => {
                "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tsplitIndex = true\n[extensions]\n\tobjectFormat = sha256\n"
            }
        };
        fs::write(&cfg_path, cfg)?;
    }

    let branch_ref = format!("refs/heads/{branch_name}");
    validate_git_ref_name(&branch_ref)?;
    // Write refs for `Layer("main")` ONLY, deferring `branch_ref` until after `.git/index`
    // sync succeeds so a failed `read-tree --reset` never advances `branch_ref` and a same-OID
    // retry always re-runs index synchronization.
    // Keep an existing file/directory layout. On a fresh mirror prefer topic/nested
    // over topic if the Layr database contains both.
    for (ref_name, oid) in all_main_refs.iter().rev() {
        if (head_oid.is_some() && ref_name == &branch_ref)
            || ref_name.starts_with("refs/stash/")
            || validate_strict_git_ref_name(ref_name).is_err()
        {
            continue;
        }
        write_ref(dot_git_dir, ref_name, &oid.to_string(), true)?;
    }
    // Remove any obsolete v2.6.4 Layr-materialized `.git/refs/stash/*` mirrors (never following
    // symlinks and never touching a native `.git/refs/stash` file) so native `git stash` works
    // cleanly after upgrade.
    let stash_dir = dot_git_dir.join("refs/stash");
    if stash_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let mut stack = vec![stash_dir.clone()];
        let mut dirs = vec![stash_dir];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(md) = p.symlink_metadata() else {
                    continue;
                };
                if md.is_symlink() {
                    continue;
                }
                if md.is_dir() {
                    dirs.push(p.clone());
                    stack.push(p);
                    continue;
                }
                let _ = fs::remove_file(&p);
            }
        }
        for d in dirs.into_iter().rev() {
            let _ = fs::remove_dir(&d);
        }
    }
    if let Ok(raw) = fs::read_to_string(dot_git_dir.join("packed-refs"))
        && raw.contains(" refs/stash/")
    {
        for (oid, rname) in packed_ref_entries(&raw) {
            if rname.starts_with("refs/stash/") {
                let _ = clean_git_cmd()
                    .arg("--git-dir")
                    .arg(dot_git_dir)
                    .args(["update-ref", "--no-deref", "-d", rname, oid])
                    .output();
            }
        }
    }

    sync_index(
        line_dir,
        dot_git_dir,
        branch_name,
        head_oid,
        None,
        None,
        true,
        None,
        Some(pool),
        None,
        new_tree_hint,
        None,
        None,
    )?;
    // If dot_git_dir is outside line_dir (e.g. native cache root for LayrFS mount),
    // expose it inside line_dir via a managed symlink.
    let line_dot_git = line_dir.join(".git");
    if dot_git_dir != line_dot_git && line_dir != dot_git_dir {
        let create = match line_dot_git.symlink_metadata() {
            Ok(meta) if meta.is_symlink() && fs::read_link(&line_dot_git)? != dot_git_dir => {
                let _ = fs::remove_file(&line_dot_git);
                true
            }
            Ok(_) => false,
            Err(_) => true,
        };
        if create {
            #[cfg(unix)]
            std::os::unix::fs::symlink(dot_git_dir, &line_dot_git)?;
        }
    }
    Ok(())
}

pub(crate) fn sync_index(
    line_dir: &Path,
    dot_git_dir: &Path,
    branch_name: &str,
    head_oid: Option<&GitOid>,
    expected_old_head: Option<Option<&str>>,
    common: Option<&Path>,
    publish: bool,
    fsmonitor: Option<&str>,
    pool: Option<&ObjectPool>,
    verified_prev: Option<(&str, Option<GitOid>, GitOid, bool)>,
    new_tree_hint: Option<GitOid>,
    stat_hint: Option<&HashMap<String, crate::stat_cache::StatEntry>>,
    tree_hint: Option<&BTreeMap<String, crate::repo_merge::GitTreeLeaf>>,
) -> Result<()> {
    // Track the last OID for which BOTH `git read-tree --reset` AND `git update-index --refresh`
    // completed cleanly. Checking this marker (in addition to `refs/heads/<branch>` and `.git/index`)
    // guarantees that even if `.git/index` was missing and `read-tree` created it before `refresh`
    // failed, a same-OID retry will still re-run full index synchronization.
    let branch_ref = format!("refs/heads/{branch_name}");
    validate_git_ref_name(&branch_ref)?;
    let synced_marker = dot_git_dir.join(INDEX_SYNCED_MARKER);
    let prev_synced_res = read_synced_index_head_checked(dot_git_dir);
    let prev_synced_oid = prev_synced_res.as_ref().ok().and_then(|o| o.clone());
    let head_path = dot_git_dir.join("HEAD");
    let had_head_file = head_path.exists();
    let index_exists = dot_git_dir.join("index").symlink_metadata().is_ok();
    if !had_head_file && (prev_synced_oid.is_some() || index_exists || prev_synced_res.is_err()) {
        bail!("refusing to overwrite Git state in {} while HEAD is missing", dot_git_dir.display());
    }
    let detached = head_oid.is_some() && is_expected_detached_branch(dot_git_dir, &branch_ref);
    let target_ref = if detached { "HEAD" } else { &branch_ref };
    let mut prev_oid = resolve_git_ref_oid(dot_git_dir, target_ref);
    let mut validated_cas_old: Option<Option<String>> = None;
    if let Some(oid) = head_oid
        && let Some(exp_opt) = expected_old_head
    {
        let mut prev_now = prev_oid.clone();
        if had_head_file {
            let cur_head = fs::read_to_string(&head_path).with_context(|| format!("read {}", head_path.display()))?;
            let trimmed = cur_head.trim();
            let valid_head = if detached {
                if GitOid::from_hex(trimmed).is_ok() {
                    if prev_now.is_none() {
                        prev_now = Some(trimmed.to_string());
                    }
                    prev_now.as_deref() == Some(trimmed)
                } else {
                    prev_now.is_none() && trimmed == format!("ref: {branch_ref}")
                }
            } else {
                trimmed == format!("ref: {branch_ref}")
            };
            if !valid_head {
                bail!("refusing to overwrite unexpected Git HEAD ({trimmed}) in {}", dot_git_dir.display());
            }
        }
        prev_oid = prev_now.clone();
        let oid_hex = oid.to_string();
        let cas_target = match (exp_opt, prev_now.as_deref()) {
            (None, None) => Some(None),
            (None, Some(po)) if po == oid_hex => Some(Some(po.to_string())),
            (Some(_), None) if !had_head_file && prev_synced_oid.is_none() => Some(None),
            (Some(exp), Some(po))
                if po == exp || po == oid_hex || (common.is_none() && prev_synced_oid.as_deref() == Some(po)) =>
            {
                Some(Some(po.to_string()))
            }
            _ => None,
        };
        let Some(old) = cas_target else {
            bail!(
                "refusing to overwrite concurrent native Git ref '{target_ref}' in {} (expected {:?}, found {:?})",
                dot_git_dir.display(),
                exp_opt,
                prev_now
            );
        };
        validated_cas_old = Some(old);
    }

    // A Git ref cannot be both a branch and a namespace (e.g. topic and
    // topic/nested). Keep the line's commit as detached HEAD in that case.
    if let Some(oid) = head_oid {
        let oid_hex = oid.to_string();
        let cas_old = validated_cas_old.as_ref().map_or(prev_oid.as_deref(), Option::as_deref);
        let target_ref = if detached { "HEAD" } else { &branch_ref };
        let fresh_mirror = !had_head_file && prev_oid.is_none() && !index_exists;
        // Git needs HEAD before read-tree. On a fresh mirror, publish ref/HEAD before read-tree so
        // a failed ref update leaves neither HEAD nor index; otherwise advance ref after index sync.
        struct TempHead<'a>(&'a Path, bool);
        impl Drop for TempHead<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let _ = fs::remove_file(self.0);
                }
            }
        }
        let mut temp_head = TempHead(&head_path, false);
        if common.is_none() && (!detached || !had_head_file) {
            fs::write(&head_path, format!("ref: {branch_ref}\n"))?;
            temp_head.1 = fresh_mirror;
        }
        if fresh_mirror {
            update_branch_ref_cas(dot_git_dir, target_ref, &oid_hex, cas_old)?;
            temp_head.1 = false;
        }

        // Upgrade preservation: if an existing line already has `refs/heads/<branch> == oid_hex`
        // and `.git/index` exists, but `.git/layr-index-synced` is absent (first run after
        // upgrading from <= v2.0.16), check whether the user has staged index changes before
        // running `read-tree --reset` so we never discard staged changes at an unchanged HEAD.
        let upgrade_same_head = prev_oid.as_deref() == Some(oid_hex.as_str()) && prev_synced_oid.is_none() && index_exists;
        let mut preserve_staged_index = false;
        let mut skip_read_tree = false;
        if upgrade_same_head {
            let diff_out = clean_git_in(dot_git_dir)
                .args(["diff-index", "--cached", "--quiet", &oid_hex])
                .output()
                .with_context(|| format!("spawn git diff-index --cached --quiet {oid_hex} in {}", dot_git_dir.display()))?;
            match diff_out.status.code() {
                Some(0) => skip_read_tree = true,
                Some(1) => preserve_staged_index = true,
                code => bail!(
                    "git diff-index --cached --quiet {oid_hex} failed in {} (exit {:?}): {}",
                    dot_git_dir.display(),
                    code,
                    String::from_utf8_lossy(&diff_out.stderr).trim()
                ),
            }
        }

        let needs_index_sync = !preserve_staged_index
            && (prev_oid.as_deref() != Some(oid_hex.as_str())
                || prev_synced_oid.as_deref() != Some(oid_hex.as_str())
                || !index_exists);
        let mut synced_index_sha: Option<GitOid> = None;
        if needs_index_sync {
            let hook = fsmonitor.filter(|_| line_dir != dot_git_dir);
            if !skip_read_tree
                && hook.is_none()
                && let Some(pool) = pool
            {
                let verified = verified_prev
                    .filter(|(p, _, _, _)| prev_synced_oid.as_deref() == Some(*p) && prev_oid.as_deref() == Some(*p));
                synced_index_sha = crate::git_index::sync_git_index_from_pool(
                    dot_git_dir,
                    line_dir,
                    pool,
                    verified,
                    oid,
                    new_tree_hint,
                    stat_hint,
                    tree_hint,
                )?;
            }
            if synced_index_sha.is_none() {
                if !skip_read_tree {
                    let mut rt = clean_git_in(dot_git_dir);
                    if let Some(h) = hook {
                        rt.current_dir(if line_dir.is_dir() { line_dir } else { dot_git_dir });
                        with_fsmonitor_hook(&mut rt, h).arg("--work-tree").arg(line_dir);
                    }
                    let rt_out = rt
                        .args(["read-tree", "--reset", &oid_hex])
                        .output()
                        .with_context(|| format!("spawn git read-tree --reset {oid_hex} in {}", dot_git_dir.display()))?;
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
                    let mut ui = clean_git_cmd();
                    if let Some(h) = hook {
                        with_fsmonitor_hook(&mut ui, h);
                    }
                    let ui_out = ui
                        .current_dir(if line_dir.is_dir() { line_dir } else { dot_git_dir })
                        .args(["--no-replace-objects", "--git-dir"])
                        .arg(dot_git_dir)
                        .arg("--work-tree")
                        .arg(line_dir)
                        .args(["update-index", "--refresh"])
                        .output()
                        .with_context(|| format!("spawn git update-index --refresh in {}", line_dir.display()))?;
                    let code = ui_out.status.code();
                    let (stdout, stderr) = (String::from_utf8_lossy(&ui_out.stdout), String::from_utf8_lossy(&ui_out.stderr));
                    let non_empty: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                    let stderr_ok = stderr
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .all(|l| hook.is_some() && l == FSMONITOR_OFFLINE_NOTICE);
                    let only_dirty = code == Some(1)
                        && stderr_ok
                        && !non_empty.is_empty()
                        && non_empty.iter().all(|l| l.ends_with(": needs update"));
                    if code != Some(0) && !only_dirty {
                        bail!(
                            "git update-index --refresh failed in {} (exit {:?}): stderr='{}' stdout='{}'",
                            line_dir.display(),
                            code,
                            stderr.trim(),
                            stdout.trim()
                        );
                    }
                }
            }
        }
        // Write ref/HEAD (using Git's own ref lock + expected-old-OID CAS) before the sync marker
        // so concurrent readers never see (DB=new, marker=new, HEAD=old) and native commits win.
        if !fresh_mirror && publish {
            if let Some(dir) = common.filter(|_| !detached) {
                if cas_old != Some(&oid_hex) {
                    update_refs(dir, [(target_ref, Some(oid_hex.as_str()), cas_old.unwrap_or(""))].into_iter())?;
                }
            } else {
                update_branch_ref_cas(dot_git_dir, target_ref, &oid_hex, cas_old)?;
            }
        }
        let verified_marker = dot_git_dir.join(INDEX_VERIFIED_MARKER);
        if needs_index_sync {
            write_file_atomic(&synced_marker, format!("{oid_hex}\n").as_bytes(), "index-synced", None, false)?;
            match synced_index_sha {
                Some(sha) => {
                    let _ = write_file_atomic(
                        &verified_marker,
                        format!("{oid_hex} {sha}\n").as_bytes(),
                        "index-verified",
                        None,
                        false,
                    );
                }
                None => {
                    let _ = fs::remove_file(&verified_marker);
                }
            }
        }
    } else {
        if let Some(dir) = common {
            if let Some(Some(old)) = expected_old_head {
                update_refs(dir, [(branch_ref.as_str(), None, old)].into_iter())?;
            } else if prev_oid.is_some() {
                bail!("refusing to overwrite native Git branch {branch_ref}");
            }
        } else {
            fs::write(head_path, format!("ref: {branch_ref}\n"))?;
        }
        if prev_oid.is_some() || prev_synced_oid.is_some() {
            for file in [dot_git_dir.join("index"), synced_marker, dot_git_dir.join(INDEX_VERIFIED_MARKER)] {
                if file.try_exists()? {
                    fs::remove_file(file)?;
                }
            }
        }
    }

    Ok(())
}

/// Reject empty, leading-`-`, or control-character Git remote URLs so an untrusted URL
/// can never be interpreted as a Git CLI option (such as `--upload-pack=...`).
pub fn validate_git_remote_url(url: &str) -> Result<()> {
    if url.is_empty() || url.starts_with('-') || url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        bail!("invalid Git remote URL '{url}'");
    }
    Ok(())
}

fn validate_git_remote_ref(remote_ref: &str) -> Result<()> {
    if remote_ref.starts_with('-') {
        bail!("invalid Git ref name '{remote_ref}'");
    }
    validate_git_ref_name(remote_ref)
}

/// Query the current OID of `remote_ref` on a Git remote via `git ls-remote`.
pub fn git_ls_remote_oid(_pool: &ObjectPool, remote_url: &str, remote_ref: &str) -> Result<Option<GitOid>> {
    validate_git_remote_url(remote_url)?;
    validate_git_remote_ref(remote_ref)?;
    let tmp = make_temp_git_bridge(GitHashAlgo::Sha1)?;
    let _guard = TempDirGuard(tmp.clone());
    git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)
}

fn git_ls_remote_oid_in_bridge(git_dir: &Path, remote_url: &str, remote_ref: &str) -> Result<Option<GitOid>> {
    validate_git_remote_url(remote_url)?;
    validate_git_remote_ref(remote_ref)?;
    let out = git_net_cmd(git_dir, layr_objects::cost::net_op::git::LS_REMOTE, remote_url)
        .args(["ls-remote", "--refs", "--", remote_url, remote_ref])
        .output()
        .context("spawn git ls-remote")?;
    if !out.status.success() {
        bail!("git ls-remote {remote_url} {remote_ref} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        if let (Some(oid_hex), Some(rname)) = (parts.next(), parts.next())
            && rname == remote_ref
        {
            return Ok(Some(GitOid::from_hex(oid_hex)?));
        }
    }
    Ok(None)
}

pub fn git_push_public_outcome(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
) -> Result<GitPushOutcome> {
    push_ref(pool, remote_url, local_oid, remote_ref, PushMode::FastForward(None), None, None)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitPushOutcome {
    UpToDate,
    Updated { pushed_commits: usize, pushed_objects: usize },
}

pub fn git_push_public_with_lease(
    pool: &ObjectPool,
    url: &str,
    oid: &GitOid,
    name: &str,
    expected: Option<&GitOid>,
) -> Result<()> {
    push_ref(pool, url, oid, name, PushMode::FastForward(expected), None, None).map(drop)
}

pub enum PushMode<'a> {
    FastForward(Option<&'a GitOid>),
    Replace(Option<&'a GitOid>),
}

pub fn push_tracked(
    pool: &ObjectPool,
    url: &str,
    oid: &GitOid,
    name: &str,
    mode: PushMode<'_>,
    lock: &fs::File,
) -> Result<GitPushOutcome> {
    push_ref(pool, url, oid, name, mode, Some(lock), None)
}

fn parse_git_pack_total(stderr: &str) -> Option<usize> {
    stderr.split(['\n', '\r']).rev().find_map(|line| {
        let rest = line.trim().strip_prefix("Total ")?;
        let (n, tail) = rest.split_once(' ')?;
        (tail.starts_with("(delta ") && tail.contains("reused ")).then(|| n.parse().ok()).flatten()
    })
}

pub(crate) fn push_ref(
    pool: &ObjectPool,
    remote_url: &str,
    local_oid: &GitOid,
    remote_ref: &str,
    mode: PushMode<'_>,
    lock: Option<&fs::File>,
    after_precheck: Option<&std::sync::Barrier>,
) -> Result<GitPushOutcome> {
    let count_commits = lock.is_some();
    validate_git_remote_url(remote_url)?;
    validate_strict_git_ref_name(remote_ref)?;
    let algo = local_oid.algo();
    let tmp = make_temp_git_bridge(algo)?;
    let _guard = TempDirGuard(tmp.clone());
    fs::write(tmp.join("objects/info/alternates"), format!("{}\n", pool.git_objects_dir_for(algo).display()))?;
    write_git_ref_checked(&tmp, remote_ref, &local_oid.to_hex())?;
    let mut cmd = git_in(&tmp);
    cmd.arg("push");
    if let Some(lock) = lock {
        // Noninteractive push reads EOF. Using the empty branch lock as stdin
        // keeps the lock in Git even if Layr dies before receive-pack finishes.
        cmd.stdin(lock.try_clone()?);
    }

    let (expected, lease) = match mode {
        PushMode::FastForward(old) => (old, old.map(GitOid::to_hex)),
        PushMode::Replace(old) => (None, Some(old.map(GitOid::to_hex).unwrap_or_default())),
    };
    if let Some(expected_old) = expected {
        // 1. Refuse history rewrites: `expected_old` MUST be an ancestor of `local_oid` before `--force-with-lease`.
        let anc = clean_git_in(&tmp)
            .args(["merge-base", "--is-ancestor", &expected_old.to_hex(), &local_oid.to_hex()])
            .output()
            .context("spawn git merge-base --is-ancestor")?;
        if !anc.status.success() {
            bail!(
                "refusing leased push of {local_oid} to {remote_ref}: expected base {expected_old} is not an ancestor of {local_oid}"
            );
        }
        // 2. Pre-check remote tip to catch the Git quirk where remote already equals `local_oid`
        //    (so `git push --force-with-lease` exits 0 "up-to-date" without verifying `expected_old`).
        let remote_actual = git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)?;
        if remote_actual.as_ref() != Some(expected_old) {
            let actual = remote_actual.map_or_else(
                || "<missing>".into(),
                |a| {
                    if a == *local_oid { format!("{a} (candidate already present on remote)") } else { a.to_hex() }
                },
            );
            bail!("git push lease mismatch on {remote_ref}: expected {expected_old}, actual {actual}; remote untouched");
        }
        if let Some(barrier) = after_precheck {
            barrier.wait();
        }
    }
    if let Some(old) = &lease {
        cmd.arg(format!("--force-with-lease={remote_ref}:{old}"));
    }

    if is_network_git_url(remote_url) {
        layr_objects::cost::record_net_subprocess(layr_objects::cost::net_op::git::PUSH, remote_url.len() as u64, 0);
    }
    let status = cmd
        .env("LC_ALL", "C")
        .args(["--porcelain", "--progress", "--", remote_url, &format!("{local_oid}:{remote_ref}")])
        .output()
        .context("spawn git push")?;
    if !status.status.success() {
        let stderr = String::from_utf8_lossy(&status.stderr)
            .lines()
            .map(|l| l.rsplit('\r').next().unwrap_or(l).trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(expected_old) = expected {
            let actual_desc = match git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref) {
                Ok(Some(a)) => a.to_hex(),
                Ok(None) => "<missing>".into(),
                Err(_) => "<unknown>".into(),
            };
            bail!("git push lease rejected on {remote_ref}: expected {expected_old}, actual {actual_desc} ({stderr})");
        }
        bail!("git push to {remote_url} failed: {stderr}");
    }

    let porcelain = String::from_utf8_lossy(&status.stdout);
    let pushed_objects = parse_git_pack_total(&String::from_utf8_lossy(&status.stderr)).unwrap_or(0);
    let rev_count = |spec: &str| -> Option<usize> {
        let out = clean_git_in(&tmp).args(["rev-list", "--count", spec]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().parse().ok()).flatten()
    };
    let mut outcome = GitPushOutcome::Updated { pushed_commits: usize::from(count_commits), pushed_objects };
    for line in porcelain.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 3 && cols[1].ends_with(remote_ref) {
            outcome = match cols[0] {
                "=" => GitPushOutcome::UpToDate,
                "*" => GitPushOutcome::Updated {
                    pushed_commits: if count_commits { rev_count(&local_oid.to_hex()).unwrap_or(1) } else { 0 },
                    pushed_objects,
                },
                _ => {
                    let old_short = cols[2]
                        .trim()
                        .split_once("...")
                        .or_else(|| cols[2].trim().split_once(".."))
                        .map(|(o, _)| o.trim())
                        .filter(|s| !s.is_empty());
                    let pushed_commits = if count_commits {
                        old_short.and_then(|old| rev_count(&format!("{old}^{{commit}}..{local_oid}"))).unwrap_or(1)
                    } else {
                        0
                    };
                    GitPushOutcome::Updated { pushed_commits, pushed_objects }
                }
            };
            break;
        }
    }
    if expected.is_some_and(|e| e != local_oid) && outcome == GitPushOutcome::UpToDate {
        bail!(
            "git push lease mismatch on {remote_ref}: expected {}, actual {local_oid} (candidate already installed concurrently; remote was up-to-date)",
            expected.unwrap()
        );
    }
    if lease.is_some() {
        let installed = git_ls_remote_oid_in_bridge(&tmp, remote_url, remote_ref)?;
        if installed.as_ref() != Some(local_oid) {
            bail!(
                "git push readback mismatch on {remote_ref}: expected installed {local_oid}, actual {}",
                installed.map_or_else(|| "<missing>".into(), |o| o.to_hex())
            );
        }
    }
    Ok(outcome)
}

fn is_network_git_url(url: &str) -> bool {
    url.starts_with("http://")
        || url.starts_with("https://")
        || url.starts_with("git://")
        || url.starts_with("ssh://")
        || (!url.starts_with('/') && !url.starts_with('.') && !url.starts_with("file://") && url.contains(':'))
}

/// Incremental Git fetch reusing `pool.git_objects_dir()` via `objects/info/alternates` and
/// advertising `known_tips` as `refs/layr-have/*` under an active `pool.import_pin()`.
pub fn git_fetch_public_with_have(
    pool: &ObjectPool,
    remote_url: &str,
    remote_ref: &str,
    known_tips: &[GitOid],
) -> Result<(GitOid, GitImport)> {
    validate_git_remote_url(remote_url)?;
    validate_git_remote_ref(remote_ref)?;
    let algo = if let Some(first) = known_tips.first() {
        first.algo()
    } else {
        git_ls_remote_oid(pool, remote_url, remote_ref)?.map_or(GitHashAlgo::Sha1, |o| o.algo())
    };
    let tmp = make_temp_git_bridge(algo)?;
    let _guard = TempDirGuard(tmp.clone());

    let mut seen = HashSet::new();
    let valid_tips: Vec<GitOid> = known_tips
        .iter()
        .copied()
        .filter(|oid| oid.algo() == algo && seen.insert(*oid))
        .filter(|oid| pool.get_git_commit(oid).ok().is_some_and(|c| pool.has_git(&c.tree)))
        .take(64)
        .collect();
    // Only hold the GC snapshot barrier during network I/O when alternates are actually exposed.
    let mut pin = None;
    if !valid_tips.is_empty() {
        pin = Some(pool.import_pin()?);
        write_alternates_atomic(
            &tmp.join("objects/info/alternates"),
            &format!("{}\n", pool.git_objects_dir_for(algo).display()),
        )?;
        let mut packed = String::from("# pack-refs with: peeled fully-peeled sorted\n");
        for (i, oid) in valid_tips.iter().enumerate() {
            packed.push_str(&format!("{oid} refs/layr-have/{i:04x}\n"));
        }
        fs::write(tmp.join("packed-refs"), packed)?;
    }

    let out = git_net_cmd(&tmp, layr_objects::cost::net_op::git::FETCH, remote_url)
        .args(["fetch", "--no-tags", "--", remote_url, &format!("{remote_ref}:refs/tmp/fetched")])
        .output()
        .context("spawn git fetch")?;
    if !out.status.success() {
        bail!("git fetch from {remote_url} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }

    let tip = rev_parse_oid(&tmp, "refs/tmp/fetched", "refs/tmp/fetched")?;
    let exclude = (!valid_tips.is_empty()).then_some("refs/layr-have/*");
    let pin = match pin {
        Some(p) => p,
        None => pool.import_pin()?,
    };
    let imported = import_git_dir_objects_inner(&tmp, pool, &[tip], exclude, Some(pin))?;
    Ok((tip, imported))
}

/// Objects copied by [`import_git_dir_objects`].
#[derive(Debug, Default)]
pub struct GitImport {
    pub imported: Vec<GitOid>,
    /// Imported blobs already found free of conflict markers while their bodies were in memory.
    pub clean_blobs: HashSet<GitOid>,
    /// [`ObjectPool::import_pin`]: keep it until a ref reaches `tip`, then drop it.
    pub pin: Option<std::fs::File>,
}

/// Import reachable canonical Git objects starting at `tip` from any existing `.git` directory
/// into `pool`. Used both by `git_fetch_public_with_have` and `layr init --from-git`.
pub fn import_git_dir_objects(git_dir: &Path, pool: &ObjectPool, tip: &GitOid) -> Result<GitImport> {
    import_git_dir_objects_multi(git_dir, pool, &[*tip])
}

/// Import reachable canonical Git objects (commits, tags, trees, blobs) starting from `tips`
/// from any existing `.git` directory into `pool` in one deduplicated pass.
pub fn import_git_dir_objects_multi(git_dir: &Path, pool: &ObjectPool, tips: &[GitOid]) -> Result<GitImport> {
    import_git_dir_objects_inner(git_dir, pool, tips, None, None)
}

fn import_git_dir_objects_inner(
    git_dir: &Path,
    pool: &ObjectPool,
    tips: &[GitOid],
    exclude_glob: Option<&str>,
    existing_pin: Option<fs::File>,
) -> Result<GitImport> {
    if tips.is_empty() {
        return Ok(GitImport { pin: existing_pin, ..Default::default() });
    }
    let mut cmd = git_in(git_dir);
    cmd.args(["rev-list", "--objects"]);
    for tip in tips {
        cmd.arg(tip.to_hex());
    }
    if let Some(glob) = exclude_glob {
        cmd.arg("--not").arg(format!("--glob={glob}"));
    }
    let rev_list = cmd.output().context("git rev-list --objects")?;
    if !rev_list.status.success() {
        bail!("git rev-list failed: {}", String::from_utf8_lossy(&rev_list.stderr));
    }

    let oids: Vec<GitOid> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(GitOid::from_hex)
        .collect::<Result<_>>()?;
    let mut seen = HashSet::with_capacity(oids.len());
    let unique: Vec<GitOid> = oids.into_iter().filter(|oid| seen.insert(*oid)).collect();
    // Packs this import reuses must survive GC until the caller records a ref to `tip`.
    let pin = Some(existing_pin.map_or_else(|| pool.import_pin(), Ok)?);
    if unique.is_empty() {
        return Ok(GitImport { pin, ..Default::default() });
    }
    let missing = pool.missing_git(&unique);
    // Like Git's `transfer.unpackLimit`: a few objects stay loose, a bulk import becomes one pack.
    if missing.len() < PACK_IMPORT_MIN_OBJECTS {
        let imported = import_git_objects_batch(git_dir, pool, &missing)?;
        require_imported(git_dir, pool, &missing, &imported)?;
        return Ok(GitImport { imported, pin, ..Default::default() });
    }
    let objects_dir = git_objects_dir(git_dir)?;
    let clean = |kind: GitObjKind, body: &[u8]| kind == GitObjKind::Blob && !crate::conflict::contains_conflict_markers(body);
    let report = pool.import_git_objects_packed(&objects_dir, &missing, &clean)?;
    // Objects outside the objects directories (e.g. a promisor remote), and objects too large to
    // read in memory from a pack, still come from Git, as loose files.
    let via_git: Vec<GitOid> = report.absent.into_iter().chain(report.large).collect();
    let from_git = import_git_objects_batch(git_dir, pool, &via_git)?;
    require_imported(git_dir, pool, &via_git, &from_git)?;
    let absent: HashSet<GitOid> = via_git.into_iter().collect();
    let mut imported = from_git;
    imported.extend(missing.into_iter().filter(|oid| !absent.contains(oid)));
    Ok(GitImport { imported, clean_blobs: report.kept.into_iter().collect(), pin })
}

/// `git rev-list` listed every one of `wanted`, so each must now be in the pool: an object that
/// neither this import nor another process stored means a damaged source repository, and
/// history must not be imported without it.
fn require_imported(git_dir: &Path, pool: &ObjectPool, wanted: &[GitOid], imported: &[GitOid]) -> Result<()> {
    let got: HashSet<&GitOid> = imported.iter().collect();
    let skipped: Vec<_> = wanted.iter().copied().filter(|oid| !got.contains(oid)).collect();
    if let Some(lost) = pool.missing_git_for_transfer(&skipped)?.into_iter().next() {
        bail!(
            "Git object {lost} is reachable in {} but could not be read; the repository is damaged (try `git fsck`)",
            git_dir.display()
        );
    }
    Ok(())
}

#[test]
fn require_imported_accepts_objects_stored_by_another_process() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("layr-require-imported-{}", uuid::Uuid::now_v7()));
    let pool = ObjectPool::open(&dir)?;
    let stored = pool.put_git_object(GitObjKind::Blob, b"stored elsewhere\n")?;
    let lost = GitOid::Sha1([9; 20]);
    require_imported(&dir, &pool, &[stored], &[])?;
    assert!(format!("{:#}", require_imported(&dir, &pool, &[stored, lost], &[]).unwrap_err()).contains(&lost.to_string()));
    #[cfg(unix)]
    {
        // A concurrent writer's pack only counts if this import can protect it from GC.
        let git = pool.git_objects_dir();
        pool.import_git_objects_packed(&git, &[stored], &|_, _| false)?;
        fs::remove_file(pool.git_path(&stored))?;
        require_imported(&dir, &pool, &[stored], &[])?;
        let outside = dir.join("outside");
        fs::rename(git.join("pack"), &outside)?;
        std::os::unix::fs::symlink(outside, git.join("pack"))?;
        assert!(pool.has_git(&stored));
        assert!(format!("{:#}", require_imported(&dir, &pool, &[stored], &[]).unwrap_err()).contains(&stored.to_string()));
    }
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// Objects at or above this count are imported as one pack instead of loose files.
const PACK_IMPORT_MIN_OBJECTS: usize = 100;

/// The objects directory of `git_dir`, following `commondir` for linked worktrees.
fn git_objects_dir(git_dir: &Path) -> Result<PathBuf> {
    let out =
        git_in(git_dir).args(["rev-parse", "--git-path", "objects"]).output().context("git rev-parse --git-path objects")?;
    if !out.status.success() {
        bail!("git rev-parse --git-path objects failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(std::env::current_dir()?.join(std::str::from_utf8(&out.stdout)?.trim_end_matches(['\r', '\n'])))
}

/// Import a batch of canonical Git objects from `git_dir` into `pool` using a single
/// `git cat-file --batch` pipe. Deduplicates OIDs, skips loose objects and packs refreshed under the GC lock,
/// and ignores `<oid> missing` responses gracefully.
pub fn import_git_objects_batch(git_dir: &Path, pool: &ObjectPool, oids: &[GitOid]) -> Result<Vec<GitOid>> {
    let mut seen = HashSet::with_capacity(oids.len());
    let unique: Vec<_> = oids.iter().copied().filter(|oid| seen.insert(*oid)).collect();
    let missing = pool.missing_git_for_transfer(&unique)?;
    if missing.is_empty() {
        return Ok(Vec::new());
    }

    let mut child = git_in(git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn git cat-file --batch")?;
    let (mut stdin, stdout, mut stderr) = (
        child.stdin.take().context("take git cat-file stdin")?,
        child.stdout.take().context("take git cat-file stdout")?,
        child.stderr.take().context("take git cat-file stderr")?,
    );
    let writer_handle = std::thread::spawn(move || -> std::io::Result<()> {
        let mut w = BufWriter::new(&mut stdin);
        for oid in unique.into_iter().filter(|oid| missing.contains(oid)) {
            writeln!(w, "{oid}")?;
        }
        w.flush()
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });

    let mut reader = BufReader::new(stdout);
    let (mut header, mut imported, mut batch, mut batch_bytes) = (String::new(), Vec::new(), Vec::with_capacity(256), 0usize);
    let flush_batch =
        |batch: &mut Vec<(GitOid, GitObjKind, Vec<u8>)>, batch_bytes: &mut usize, imported: &mut Vec<GitOid>| -> Result<()> {
            batch.par_iter().try_for_each(|(oid, kind, data)| -> Result<()> {
                let stored = pool.put_git_object_with(oid.algo(), *kind, data)?;
                if stored != *oid {
                    bail!("canonical Git {} mismatch on import: git={oid}, layr={stored}", oid.algo());
                }
                Ok(())
            })?;
            imported.extend(batch.iter().map(|(oid, _, _)| *oid));
            batch.clear();
            *batch_bytes = 0;
            Ok(())
        };
    let parse_res: Result<()> = (|| {
        loop {
            header.clear();
            if reader.read_line(&mut header).context("read git cat-file --batch header")? == 0 {
                break;
            }
            let line = header.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() == 2 && parts[1] == "missing" {
                continue;
            }
            if parts.len() < 3 {
                bail!("unexpected git cat-file --batch header: '{line}'");
            }
            let oid = GitOid::from_hex(parts[0])?;
            let size: usize = parts[2].parse().with_context(|| format!("parse size in git cat-file --batch header: '{line}'"))?;
            let mut obj_buf = vec![0u8; size];
            reader.read_exact(&mut obj_buf).with_context(|| format!("read {size} bytes for git object {oid}"))?;
            reader.read_exact(&mut [0u8; 1]).with_context(|| format!("read trailing newline after git object {oid}"))?;
            let Ok(kind) = GitObjKind::from_str(parts[1]) else {
                continue;
            };
            batch_bytes = batch_bytes.saturating_add(size);
            batch.push((oid, kind, obj_buf));
            if batch.len() >= 256 || batch_bytes >= 32 * 1024 * 1024 {
                flush_batch(&mut batch, &mut batch_bytes, &mut imported)?;
            }
        }
        flush_batch(&mut batch, &mut batch_bytes, &mut imported)
    })();

    drop(reader);
    let status = child.wait().context("wait git cat-file --batch")?;
    let writer_res = writer_handle.join();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    parse_res?;
    if !status.success() {
        bail!("git cat-file --batch failed: {}", String::from_utf8_lossy(&stderr_bytes).trim());
    }
    writer_res
        .map_err(|_| anyhow!("git cat-file --batch stdin writer thread panicked"))?
        .context("write to git cat-file --batch stdin")?;
    Ok(imported)
}

fn make_temp_git_bridge(algo: GitHashAlgo) -> Result<PathBuf> {
    let tmp = std::env::temp_dir().join(format!("layr2-gitbridge-{}-{}", std::process::id(), rand::random::<u32>()));
    fs::create_dir_all(tmp.join("objects/info"))?;
    fs::create_dir_all(tmp.join("refs/heads"))?;
    fs::write(tmp.join("HEAD"), "ref: refs/heads/main\n")?;
    let cfg = match algo {
        GitHashAlgo::Sha1 => "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
        GitHashAlgo::Sha256 => "[core]\n\trepositoryformatversion = 1\n\tbare = true\n[extensions]\n\tobjectFormat = sha256\n",
    };
    fs::write(tmp.join("config"), cfg)?;
    Ok(tmp)
}

/// Use Git's ref locks and compare with the observed value, including packed
/// refs. A zero old OID requires absence. A zero new OID removes the ref.
pub(crate) fn update_mirrors<'a>(dg: &Path, edits: impl Iterator<Item = (&'a str, Option<&'a str>, &'a str)>) {
    if let Err(e) = update_refs_inner(dg, edits, false, None) {
        eprintln!("warning: cannot update refs in {}: {e:#}", dg.display());
    }
}

pub(crate) fn update_refs<'a>(dg: &Path, edits: impl Iterator<Item = (&'a str, Option<&'a str>, &'a str)>) -> Result<()> {
    update_refs_inner(dg, edits, true, None)
}

/// Git rejects updating HEAD and its referent through the same checkout.
/// Address the linked HEAD explicitly from the common repository instead.
pub(crate) fn detach_and_delete(dg: &Path, id: &str, branch: &str, old: &str) -> Result<()> {
    let head = format!("worktrees/{id}/HEAD");
    validate_git_ref_name(&head)?;
    let oid = GitOid::from_hex(old)?;
    update_refs_inner(dg, [(branch, None, old)].into_iter(), true, Some(format!("update {head} {oid} {oid}\n")))
}

pub(crate) fn detach_head(dir: &Path, branch: &str, tip: &str, old: Option<&str>) -> Result<()> {
    if old.is_some() {
        return update_branch_ref_cas(dir, "HEAD", tip, old);
    }
    replace_symbolic_head(dir, branch, &GitOid::from_hex(tip)?.to_string())
}

pub(crate) fn replace_symbolic_head(dir: &Path, branch: &str, value: &str) -> Result<()> {
    // Git rejects a zero-OID CAS against a dangling symref. Hold its actual
    // HEAD lock and compare the symbolic target before replacing it.
    let lock = dir.join("HEAD.lock");
    let head = dir.join("HEAD");
    let mut file = fs::File::create_new(&lock)?;
    let result = (|| -> Result<()> {
        if fs::read_to_string(&head)?.trim().strip_prefix("ref:").map(str::trim) != Some(branch) {
            bail!("Git HEAD moved before detaching {branch}");
        }
        writeln!(file, "{value}")?;
        drop(file);
        fs::rename(&lock, head)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(lock);
    }
    result
}

fn check_ref_and_log_paths(base: &Path, name: &str) -> Result<()> {
    for path in [name, &format!("logs/{name}")] {
        crate::Repo::ensure_no_symlink_ancestors(base, path)?;
        if base.join(path).symlink_metadata().is_ok_and(|m| !m.is_file()) {
            bail!("invalid Git path {path}");
        }
    }
    Ok(())
}

pub(crate) fn reattach_head(dir: &Path, id: &str, branch: &str, oid: Option<&str>) -> Result<()> {
    validate_strict_git_ref_name(branch)?;
    let common = dir.parent().and_then(Path::parent).context("missing common Git directory")?;
    check_ref_and_log_paths(common, branch)?;
    check_ref_and_log_paths(dir, "HEAD")?;
    let expected = match oid {
        Some(oid) => GitOid::from_hex(oid)?.to_string(),
        None => format!("ref: refs/layr/unborn/{id}"),
    };
    let verify = || -> Result<()> {
        if fs::read_to_string(dir.join("HEAD"))?.trim() != expected {
            bail!("Git HEAD moved before reattach");
        }
        Ok(())
    };
    verify()?;
    if let Some(old) = oid {
        update_refs(common, [(branch, Some(old), "")].into_iter())?;
    } else if resolve_git_head_checked(dir, None, None)?.is_some() || resolve_git_ref_oid(common, branch).is_some() {
        bail!("cannot restore unborn branch {branch}");
    }
    let result = verify().and_then(|_| set_symbolic_head(dir, branch));
    if let Err(e) = result {
        if let Some(old) = oid {
            update_refs(common, [(branch, None, old)].into_iter())
                .with_context(|| format!("{e:#}; also failed to roll back {branch}"))?;
        }
        return Err(e);
    }
    Ok(())
}

pub(crate) fn set_symbolic_head(dir: &Path, target: &str) -> Result<()> {
    let out = clean_git_in(dir).args(["-c", "core.hooksPath=/dev/null", "symbolic-ref", "HEAD", target]).output()?;
    if !out.status.success() {
        bail!("cannot set HEAD to {target}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn update_refs_inner<'a>(
    dg: &Path,
    edits: impl Iterator<Item = (&'a str, Option<&'a str>, &'a str)>,
    atomic: bool,
    head_edit: Option<String>,
) -> Result<()> {
    fn command(dg: &Path, name: &str, new: Option<&str>, old: &str) -> Result<String> {
        validate_strict_git_ref_name(name)?;
        check_ref_and_log_paths(dg, name)?;
        if fs::read_to_string(dg.join(name)).is_ok_and(|v| v.starts_with("ref:")) {
            bail!("symbolic ref {name}");
        }
        let zero = detect_git_hash_algo_from_config(dg)?.zero();
        let old = if old.is_empty() && new.is_some() { zero } else { GitOid::from_hex(old)? };
        let new = new.map(GitOid::from_hex).transpose()?.unwrap_or(zero);
        Ok(format!("update {name} {new} {old}\n"))
    }

    fn apply(dg: &Path, commands: &[String], atomic: bool) -> Result<()> {
        if commands.is_empty() {
            return Ok(());
        }
        let mut git = clean_git_cmd()
            .current_dir(dg)
            .args(["--git-dir", ".", "-c", "core.hooksPath=/dev/null", "update-ref", "--no-deref", "--stdin"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let sent = git.stdin.take().unwrap().write_all(commands.concat().as_bytes());
        let out = git.wait_with_output()?;
        if sent.is_ok() && out.status.success() {
            return Ok(());
        }
        // One contended or conflicting ref must not prevent unrelated updates.
        if atomic || commands.len() == 1 {
            bail!("git update-ref failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let (left, right) = commands.split_at(commands.len() / 2);
        apply(dg, left, false).and(apply(dg, right, false))
    }

    if atomic {
        let mut commands = edits.map(|(n, new, old)| command(dg, n, new, old)).collect::<Result<Vec<_>>>()?;
        commands.extend(head_edit);
        return apply(dg, &commands, true);
    }
    let commands: Vec<_> = edits
        .filter_map(|(name, new, old)| {
            command(dg, name, new, old)
                .inspect_err(|e| eprintln!("warning: cannot mirror {name} in {}: {e:#}", dg.display()))
                .ok()
        })
        .collect();
    apply(dg, &commands, false)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod pack_progress_tests {
    use super::parse_git_pack_total;

    #[test]
    fn parse_git_pack_total_handles_progress_variants() {
        assert_eq!(parse_git_pack_total("Total 12 (delta 3), reused 0 (delta 0), pack-reused 0 (from 0)\n"), Some(12));
        assert_eq!(
            parse_git_pack_total(
                "Enumerating objects: 3, done.\rWriting objects: 100% (3/3), done.\rTotal 0 (delta 0), reused 0 (delta 0)\n"
            ),
            Some(0)
        );
        assert_eq!(parse_git_pack_total("remote: Total 99 (delta 1), reused 0 (delta 0)\n"), None);
        assert_eq!(parse_git_pack_total("Everything up-to-date\n"), None);
        assert_eq!(parse_git_pack_total("Total 5 (delta 1)\n"), None);
    }

    #[test]
    fn git_fetch_public_with_have_imports_only_new_objects() {
        let dir = std::env::temp_dir().join(format!("layr-git-have-{}", uuid::Uuid::now_v7().simple()));
        let (src, bare, pool_dir) = (dir.join("src"), dir.join("bare.git"), dir.join("pool"));
        std::fs::create_dir_all(&src).unwrap();
        let run = |d: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(d)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &dir)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&dir, &["init", "--bare", "-q", bare.to_str().unwrap()]);
        run(&src, &["init", "-q", "-b", "main"]);
        for i in 0..10 {
            std::fs::write(src.join(format!("f{i}.txt")), format!("content-{i}\n")).unwrap();
        }
        run(&src, &["add", "."]);
        run(&src, &["commit", "-qm", "initial"]);
        run(&src, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);

        let pool = layr_objects::ObjectPool::open(&pool_dir).unwrap();
        let (tip1, imp1) = super::git_fetch_public_with_have(&pool, bare.to_str().unwrap(), "refs/heads/main", &[]).unwrap();
        assert!(imp1.imported.len() >= 12);
        drop(imp1);

        // No-op fetch with known tip imports 0 objects.
        let (tip1_again, imp_noop) =
            super::git_fetch_public_with_have(&pool, bare.to_str().unwrap(), "refs/heads/main", &[tip1]).unwrap();
        assert_eq!(tip1_again, tip1);
        assert_eq!(imp_noop.imported.len(), 0);
        drop(imp_noop);

        // Single-file commit fetch imports only commit + root tree + new blob (3 objects).
        std::fs::write(src.join("f0.txt"), "updated-0\n").unwrap();
        run(&src, &["add", "f0.txt"]);
        run(&src, &["commit", "-qm", "update f0"]);
        run(&src, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
        let (tip2, imp2) = super::git_fetch_public_with_have(&pool, bare.to_str().unwrap(), "refs/heads/main", &[tip1]).unwrap();
        assert_ne!(tip2, tip1);
        assert_eq!(imp2.imported.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_remote_commands_reject_option_like_urls_and_refs() {
        let dir = std::env::temp_dir().join(format!("layr-git-url-check-{}", uuid::Uuid::now_v7().simple()));
        let pool = layr_objects::ObjectPool::open(dir.join("pool")).unwrap();
        let marker = dir.join("pwned");
        let evil_url = format!("--upload-pack=touch {}", marker.display());
        let oid = layr_objects::GitOid::Sha1([1; 20]);

        for bad_url in ["", "-u", evil_url.as_str(), "https://example.com/a\nb.git"] {
            assert!(super::validate_git_remote_url(bad_url).is_err(), "expected rejection for '{bad_url}'");
            assert!(super::git_ls_remote_oid(&pool, bad_url, "refs/heads/main").is_err());
            assert!(super::git_fetch_public_with_have(&pool, bad_url, "refs/heads/main", &[]).is_err());
            assert!(super::git_push_public_outcome(&pool, bad_url, &oid, "refs/heads/main").is_err());
        }
        assert!(super::git_ls_remote_oid(&pool, "https://example.com/repo.git", "--heads").is_err());
        assert!(super::git_fetch_public_with_have(&pool, "https://example.com/repo.git", "--all", &[]).is_err());
        assert!(!marker.exists(), "Git option injection must never execute");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod fsmonitor_valid_tests {
    use super::mark_index_fsmonitor_valid;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Every entry becomes fsmonitor-valid except the ones at or under a reported write.
    #[test]
    fn marks_entries_valid_except_written_paths() {
        let dir = std::env::temp_dir().join(format!("layr-fsmn-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        for f in ["a", "b", "src/c", "src/d"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        git(&dir, &["init", "-q"]);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "x"]);
        let hook = dir.join(".git/hook.sh");
        std::fs::write(&hook, "#!/bin/sh\nprintf 'tok\\0'\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let hook = hook.to_str().unwrap();
        for (k, v) in [
            ("core.fsmonitor", hook),
            ("core.fsmonitorHookVersion", "2"),
            ("core.untrackedCache", "true"),
            ("fsmonitor.allowRemote", "true"),
        ] {
            git(&dir, &["config", k, v]);
        }
        assert_eq!(
            mark_index_fsmonitor_valid(&dir, &dir.join(".git"), hook, || Ok(vec!["b".into(), "src/".into()])).unwrap(),
            None
        );
        // `ls-files -f` prints a lower-case tag for an fsmonitor-valid entry.
        assert_eq!(git(&dir, &["ls-files", "-f"]), "h a\nH b\nH src/c\nH src/d\n");

        // Without the list of writes every mark is taken back: Git checks every file.
        let why = mark_index_fsmonitor_valid(&dir, &dir.join(".git"), hook, || anyhow::bail!("host gone")).unwrap();
        assert!(why.is_some_and(|w| w.contains("host gone")));
        assert_eq!(git(&dir, &["ls-files", "-f"]), "H a\nH b\nH src/c\nH src/d\n");

        // When the marks cannot be taken back either, the caller gets an error, not a warning.
        let lock = dir.join(".git/index.lock");
        let err = mark_index_fsmonitor_valid(&dir, &dir.join(".git"), hook, || {
            std::fs::write(&lock, "")?;
            anyhow::bail!("host gone")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("taking back the fsmonitor marks also failed"), "{err:#}");
        std::fs::remove_file(&lock).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `sync_index` on a live worktree keeps `FSMN` and zero-stat `h` entries using only the
    /// explicit Layr hook, while `None` keeps `-c core.fsmonitor=false` for native lines.
    #[cfg(unix)]
    #[test]
    fn sync_index_preserves_fsmonitor_valid_with_explicit_hook() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("layr-sync-fsmn-{}", uuid::Uuid::now_v7().simple()));
        let (src, common, wt) = (base.join("src"), base.join("common.git"), base.join("wt"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        git(&src, &["init", "-q"]);
        std::fs::write(src.join("a.txt"), "a1\n").unwrap();
        std::fs::write(src.join("b.txt"), "b1\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "c1"]);
        let c1 = layr_objects::GitOid::from_hex(git(&src, &["rev-parse", "HEAD"]).trim()).unwrap();
        std::fs::write(src.join("a.txt"), "a2\n").unwrap();
        git(&src, &["add", "a.txt"]);
        git(&src, &["commit", "-qm", "c2"]);
        let c2 = layr_objects::GitOid::from_hex(git(&src, &["rev-parse", "HEAD"]).trim()).unwrap();

        git(&base, &["init", "--bare", "-q", common.to_str().unwrap()]);
        git(&common, &["config", "extensions.worktreeConfig", "true"]);
        git(&common, &["config", "--unset", "core.bare"]);
        std::fs::write(common.join("config.worktree"), "[core]\n\tbare = true\n").unwrap();
        git(&src, &["push", "-q", common.to_str().unwrap(), &format!("{c2}:refs/heads/live")]);

        let wdir = common.join("worktrees/s1");
        std::fs::create_dir_all(&wdir).unwrap();
        std::fs::write(wdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(wdir.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        std::fs::write(wdir.join("HEAD"), "ref: refs/heads/live\n").unwrap();
        std::fs::write(wdir.join("locked"), "test\n").unwrap();
        std::os::unix::fs::symlink(&wdir, wt.join(".git")).unwrap();
        std::fs::write(wt.join("a.txt"), "a1\n").unwrap();
        std::fs::write(wt.join("b.txt"), "b1\n").unwrap();
        git(&common, &["update-ref", "refs/heads/live", &c1.to_hex()]);

        let hook = base.join("hook.sh");
        std::fs::write(&hook, "#!/bin/sh\nprintf 'tok\\0'\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook_str = format!("'{}'", hook.to_str().unwrap());
        std::fs::write(wdir.join("config.worktree"), super::live_worktree_config(&hook_str)).unwrap();
        // Prime index with zero stat + fsmonitor-valid on every entry.
        super::sync_index(&wdir, &wdir, "live", Some(&c1), None, Some(&common), true, None, None, None, None, None, None)
            .unwrap();
        assert_eq!(mark_index_fsmonitor_valid(&wt, &wdir, &hook_str, || Ok(vec![])).unwrap(), None);

        // Poison worktree config with a hostile monitor; sync_index must ignore it in both modes.
        git(&wdir, &["config", "--worktree", "core.fsmonitor", "exit 1"]);
        std::fs::write(wt.join("a.txt"), "a2\n").unwrap();
        std::fs::set_permissions(wt.join("b.txt"), std::fs::Permissions::from_mode(0o000)).unwrap();

        super::sync_index(
            &wt,
            &wdir,
            "live",
            Some(&c2),
            Some(Some(&c1.to_hex())),
            Some(&common),
            true,
            Some(&hook_str),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // Restore trusted config only for inspecting ls-files.
        git(&wdir, &["config", "--worktree", "core.fsmonitor", &hook_str]);
        let flags = git(&wt, &["ls-files", "-f"]);
        assert_eq!(flags, "H a.txt\nh b.txt\n");
        let debug = git(&wt, &["ls-files", "--debug", "b.txt"]);
        assert!(debug.contains("ctime: 0:0") && debug.contains("size: 0"), "untouched file was stat/read: {debug}");

        // Native mode (`fsmonitor = None`) ignores hostile config.worktree too.
        std::fs::set_permissions(wt.join("b.txt"), std::fs::Permissions::from_mode(0o644)).unwrap();
        git(&wdir, &["config", "--worktree", "core.fsmonitor", "exit 1"]);
        std::fs::write(wt.join("a.txt"), "a1\n").unwrap();
        super::sync_index(
            &wt,
            &wdir,
            "live",
            Some(&c1),
            Some(Some(&c2.to_hex())),
            Some(&common),
            true,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        // Dirty tracked file + offline hook notice on stderr must succeed, while unexpected stderr fails closed.
        let offline = base.join("offline.sh");
        std::fs::write(
            &offline,
            format!("#!/bin/sh\necho '{}' >&2\nprintf 'layr:offline\\0/\\0'\n", super::FSMONITOR_OFFLINE_NOTICE),
        )
        .unwrap();
        std::fs::set_permissions(&offline, std::fs::Permissions::from_mode(0o755)).unwrap();
        let offline_str = format!("'{}'", offline.to_str().unwrap());
        std::fs::write(wt.join("a.txt"), "a2\n").unwrap();
        std::fs::write(wt.join("b.txt"), "dirty-b\n").unwrap();
        super::sync_index(
            &wt,
            &wdir,
            "live",
            Some(&c2),
            Some(Some(&c1.to_hex())),
            Some(&common),
            true,
            Some(&offline_str),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let noisy = base.join("noisy.sh");
        std::fs::write(&noisy, "#!/bin/sh\necho 'unexpected hook failure' >&2\nprintf 'layr:offline\\0/\\0'\n").unwrap();
        std::fs::set_permissions(&noisy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let noisy_str = format!("'{}'", noisy.to_str().unwrap());
        std::fs::write(wt.join("a.txt"), "a1\n").unwrap();
        assert!(
            super::sync_index(
                &wt,
                &wdir,
                "live",
                Some(&c1),
                Some(Some(&c2.to_hex())),
                Some(&common),
                true,
                Some(&noisy_str),
                None,
                None,
                None,
                None,
                None
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detect_and_set_git_hash_algo_config_edge_cases() {
        use super::{detect_git_hash_algo_from_config, set_git_config_object_format};
        use layr_objects::GitHashAlgo;
        let base = std::env::temp_dir().join(format!("layr-git-algo-cfg-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&base).unwrap();
        // Missing config fails closed.
        assert!(detect_git_hash_algo_from_config(&base).is_err());

        // Quoted value with inline comment parses as SHA-256 without spawning Git.
        let cfg = base.join("config");
        std::fs::write(&cfg, "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectFormat = \"sha256\" ; note\n")
            .unwrap();
        assert_eq!(detect_git_hash_algo_from_config(&base).unwrap(), GitHashAlgo::Sha256);

        // Unknown objectFormat fails closed.
        std::fs::write(&cfg, "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectFormat = blake99\n").unwrap();
        assert!(detect_git_hash_algo_from_config(&base).is_err());

        // set_git_config_object_format toggles cleanly in both directions, including over explicit sha1.
        let with_sha1 = "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n\tobjectFormat = sha1\n";
        let as_256 = set_git_config_object_format(with_sha1, GitHashAlgo::Sha256);
        std::fs::write(&cfg, &as_256).unwrap();
        assert_eq!(detect_git_hash_algo_from_config(&base).unwrap(), GitHashAlgo::Sha256);
        assert!(as_256.contains("worktreeConfig = true"));
        let back_1 = set_git_config_object_format(&as_256, GitHashAlgo::Sha1);
        std::fs::write(&cfg, &back_1).unwrap();
        assert_eq!(detect_git_hash_algo_from_config(&base).unwrap(), GitHashAlgo::Sha1);
        assert!(!back_1.contains("objectFormat"));
        assert!(back_1.contains("worktreeConfig = true"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
