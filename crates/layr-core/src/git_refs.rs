//! In-process reads and compare-and-swap updates of refs in Layr's line Git mirrors.
//!
//! Layr mirrors public refs into every line's `.git/`. Spawning `git` once or more per line
//! made `close`, `land` and every other ref fan-out cost O(lines) processes. This module
//! speaks Git's `files` ref backend directly, with the same lock protocol as Git
//! (`<ref>.lock` and `packed-refs.lock` created exclusively), so a concurrent native Git
//! command in the same `.git/` still serializes against Layr. Other ref backends (reftable)
//! fail closed: Layr mirrors are created as `files` repositories.

use anyhow::{anyhow, bail, Context, Result};
use layr_objects::GitOid;
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::git::validate_strict_git_ref_name;

/// Git's default `core.filesRefLockTimeout` and `core.packedRefsTimeout`.
const REF_LOCK_TIMEOUT: Duration = Duration::from_millis(100);
const PACKED_LOCK_TIMEOUT: Duration = Duration::from_millis(1000);

/// Fail closed unless `dg` stores refs in Git's `files` backend.
pub(crate) fn ensure_files_backend(dg: &Path) -> Result<()> {
    let storage = config_value(dg, "core", "refstorage").or_else(|| config_value(dg, "extensions", "refstorage"));
    if storage.as_deref().is_some_and(|v| !v.eq_ignore_ascii_case("files")) || dg.join("reftable").exists() {
        bail!("unsupported Git ref storage in {} (Layr mirrors need the files backend)", dg.display());
    }
    Ok(())
}

/// Same result as `git symbolic-ref -q HEAD`: the branch `HEAD` points at, or `None` when detached.
pub(crate) fn read_head_target(dg: &Path) -> Result<Option<String>> {
    let path = dg.join("HEAD");
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) { bail!("cannot read Git HEAD in {}", dg.display()); }
    let raw = fs::read_to_string(&path).with_context(|| format!("cannot read Git HEAD in {}", dg.display()))?;
    let raw = raw.trim();
    if let Some(target) = raw.strip_prefix("ref:") { return Ok(Some(target.trim().to_owned())); }
    if GitOid::from_hex(raw).is_ok() { return Ok(None); }
    bail!("cannot read Git HEAD in {}", dg.display())
}

/// Same result as `git for-each-ref --format='%(refname) %(objectname)' <scopes>`: an empty
/// `scopes` lists every ref, otherwise each scope is an exact ref name or a ref directory.
/// Broken loose refs are skipped, as Git skips them.
pub(crate) fn read_refs(dg: &Path, scopes: &[&str]) -> Result<BTreeMap<String, String>> {
    let packed = read_packed(dg)?;
    let roots: Vec<&str> = if scopes.is_empty() { vec!["refs"] } else { scopes.iter().map(|s| s.trim_end_matches('/')).collect() };
    let in_scope = |name: &str| roots.iter().any(|r| name == *r || name.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')));
    let mut out: BTreeMap<String, String> = packed.iter().filter(|(n, _)| in_scope(n)).map(|(n, o)| (n.clone(), o.clone())).collect();
    let mut loose = BTreeMap::new();
    for root in &roots {
        if validate_ref_path(root).is_err() { continue; }
        collect_loose(&dg.join(root), root, &mut loose)?;
    }
    for (name, value) in loose {
        match value {
            Loose::Oid(oid) => { out.insert(name, oid); }
            Loose::Symbolic(target) => match resolve_ref(dg, &target)? {
                Some(oid) => { out.insert(name, oid); }
                None => { out.remove(&name); }
            },
            Loose::Broken => { out.remove(&name); }
        }
    }
    Ok(out)
}

/// The commit a ref names, following symbolic refs; `None` when absent or broken.
pub(crate) fn resolve_ref(dg: &Path, name: &str) -> Result<Option<String>> {
    let mut name = name.to_owned();
    for _ in 0..5 {
        if validate_ref_path(&name).is_err() { return Ok(None); }
        match read_loose(&dg.join(&name))? {
            Some(Loose::Oid(oid)) => return Ok(Some(oid)),
            Some(Loose::Symbolic(target)) => name = target,
            Some(Loose::Broken) => return Ok(None),
            None => return Ok(read_packed(dg)?.remove(&name)),
        }
    }
    Ok(None)
}

/// One `update <name> <new> <old>` of `git update-ref --no-deref --stdin`: `new = None` deletes
/// and `old = ZERO` requires the ref to be absent. Hooks never run.
pub(crate) fn cas_update(dg: &Path, name: &str, new: Option<GitOid>, old: GitOid) -> Result<()> {
    validate_strict_git_ref_name(name)?;
    let out = cas_update_locked(dg, name, new, old);
    // Like Git, never leave directories created for a lock behind after a refusal.
    if out.is_err() { remove_empty_parents(dg, name); }
    out
}

fn cas_update_locked(dg: &Path, name: &str, new: Option<GitOid>, old: GitOid) -> Result<()> {
    let path = dg.join(name);
    if new.is_some() && let Some(other) = read_packed(dg)?.keys().find(|p| is_dir_prefix(p, name) || is_dir_prefix(name, p)) {
        bail!("cannot lock ref '{name}': '{other}' exists");
    }
    let lock_path = dg.join(format!("{name}.lock"));
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("cannot lock ref '{name}': cannot create {}", parent.display()))?;
    }
    let mut lock = LockFile::acquire(&lock_path, REF_LOCK_TIMEOUT).with_context(|| format!("cannot lock ref '{name}'"))?;
    let packed = read_packed(dg)?;
    if new.is_some() && fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) && fs::remove_dir(&path).is_err() {
        bail!("cannot lock ref '{name}': there is a non-empty directory '{}'", path.display());
    }
    let loose = match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => bail!("cannot lock ref '{name}': {} is not a regular file", path.display()),
        Ok(_) => read_loose(&path)?,
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let current = match &loose {
        Some(Loose::Oid(oid)) => Some(oid.clone()),
        Some(Loose::Symbolic(_)) => bail!("cannot lock ref '{name}': symbolic ref"),
        Some(Loose::Broken) => bail!("cannot lock ref '{name}': unable to resolve reference"),
        None => packed.get(name).cloned(),
    };
    let current_oid = current.as_deref().map(GitOid::from_hex).transpose()?.unwrap_or(GitOid::ZERO);
    if current_oid != old {
        if old == GitOid::ZERO { bail!("cannot lock ref '{name}': reference already exists"); }
        if current.is_none() { bail!("cannot lock ref '{name}': unable to resolve reference"); }
        bail!("cannot lock ref '{name}': is at {current_oid} but expected {old}");
    }
    match new {
        Some(new) => {
            if let Some(other) = packed.keys().find(|p| is_dir_prefix(p, name) || is_dir_prefix(name, p)) {
                bail!("cannot lock ref '{name}': '{other}' exists");
            }
            lock.file.write_all(format!("{new}\n").as_bytes())?;
            append_reflog(dg, name, old, new)?;
            lock.commit(&path)?;
        }
        None => {
            if packed.contains_key(name) { remove_packed(dg, name)?; }
            if loose.is_some() { fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))?; }
            drop(lock);
            let log = dg.join("logs").join(name);
            if fs::symlink_metadata(&log).is_ok_and(|m| m.is_file()) { fs::remove_file(&log)?; }
            remove_empty_parents(dg, name);
            remove_empty_parents(&dg.join("logs"), name);
        }
    }
    Ok(())
}

enum Loose { Oid(String), Symbolic(String), Broken }

fn read_loose(path: &Path) -> Result<Option<Loose>> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => return Ok(None),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::NotADirectory => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
    let raw = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let raw = raw.trim();
    Ok(Some(if let Some(target) = raw.strip_prefix("ref:") {
        Loose::Symbolic(target.trim().to_owned())
    } else if GitOid::from_hex(raw).is_ok() {
        Loose::Oid(raw.to_owned())
    } else {
        Loose::Broken
    }))
}

fn collect_loose(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Loose>) -> Result<()> {
    let meta = match fs::symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound || e.kind() == ErrorKind::NotADirectory => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
    };
    if meta.is_file() {
        if validate_strict_git_ref_name(prefix).is_ok() && let Some(v) = read_loose(dir)? { out.insert(prefix.to_owned(), v); }
        return Ok(());
    }
    if !meta.is_dir() { return Ok(()); }
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let Some(file) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if file.ends_with(".lock") { continue; }
        collect_loose(&entry.path(), &format!("{prefix}/{file}"), out)?;
    }
    Ok(())
}

fn read_packed(dg: &Path) -> Result<BTreeMap<String, String>> {
    let path = dg.join("packed-refs");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        if line.starts_with('#') || line.starts_with('^') || line.is_empty() { continue; }
        let Some((oid, name)) = line.split_once(' ') else { bail!("corrupt {}: {line}", path.display()) };
        if GitOid::from_hex(oid).is_err() { bail!("corrupt {}: {line}", path.display()); }
        out.insert(name.to_owned(), oid.to_owned());
    }
    Ok(out)
}

/// Drop one entry (and its peeled `^` line) from `packed-refs` under `packed-refs.lock`.
fn remove_packed(dg: &Path, name: &str) -> Result<()> {
    let path = dg.join("packed-refs");
    let mut lock = LockFile::acquire(&dg.join("packed-refs.lock"), PACKED_LOCK_TIMEOUT).context("cannot lock packed-refs")?;
    let raw = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut body = String::with_capacity(raw.len());
    let mut skipping = false;
    for line in raw.lines() {
        if line.starts_with('^') && skipping { continue; }
        skipping = line.split_once(' ').is_some_and(|(_, n)| n == name) && !line.starts_with('#');
        if !skipping { body.push_str(line); body.push('\n'); }
    }
    lock.file.write_all(body.as_bytes())?;
    lock.commit(&path)
}

fn is_dir_prefix(parent: &str, child: &str) -> bool {
    child.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
}

/// Ref paths read from disk or SQLite never escape `.git/`.
fn validate_ref_path(name: &str) -> Result<()> {
    if name != "refs" { crate::git::validate_git_ref_name(name)?; }
    if !(name == "refs" || name.starts_with("refs/")) { bail!("invalid Git ref name '{name}'"); }
    Ok(())
}

/// Git keeps `refs/<kind>/` and `logs/refs/<kind>/` but prunes emptied directories below them.
fn remove_empty_parents(root: &Path, name: &str) {
    let mut parts: Vec<&str> = name.split('/').collect();
    parts.pop();
    while parts.len() > 2 {
        if fs::remove_dir(root.join(parts.join("/"))).is_err() { break; }
        parts.pop();
    }
}

/// Git's `core.logAllRefUpdates` default for a non-bare repository logs branches, remote
/// tracking refs and notes; an existing reflog is always appended to.
fn append_reflog(dg: &Path, name: &str, old: GitOid, new: GitOid) -> Result<()> {
    let log = dg.join("logs").join(name);
    let exists = match fs::symlink_metadata(&log) {
        Ok(m) if m.is_file() => true,
        Ok(_) => bail!("invalid Git reflog {}", log.display()),
        Err(_) => false,
    };
    if !exists {
        let mode = config_value(dg, "core", "logallrefupdates").map(|v| v.to_ascii_lowercase());
        let wanted = match mode.as_deref() {
            Some("always") => true,
            Some("false" | "no" | "off" | "0") => false,
            _ => ["refs/heads/", "refs/remotes/", "refs/notes/"].iter().any(|p| name.starts_with(p)),
        };
        if !wanted { return Ok(()); }
    }
    let Some(ident) = committer_ident() else { return Ok(()) };
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Some(parent) = log.parent() { fs::create_dir_all(parent)?; }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&log).with_context(|| format!("cannot open {}", log.display()))?;
    f.write_all(format!("{old} {new} {} {secs} {}\n", ident.0, ident.1).as_bytes())?;
    Ok(())
}

/// `git var GIT_COMMITTER_IDENT`, resolved once per process: one Git spawn for any number of
/// reflog entries. Without an identity Git would still log, so Layr warns and skips.
fn committer_ident() -> Option<&'static (String, String)> {
    static IDENT: OnceLock<Option<(String, String)>> = OnceLock::new();
    IDENT.get_or_init(|| {
        let parsed = crate::git::clean_git_cmd().args(["var", "GIT_COMMITTER_IDENT"]).output().ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
                let (rest, tz) = s.rsplit_once(' ')?;
                let (who, _ts) = rest.rsplit_once(' ')?;
                Some((who.to_owned(), tz.to_owned()))
            });
        if parsed.is_none() { eprintln!("warning: no Git committer identity; Layr mirror ref updates are not written to reflogs"); }
        parsed
    }).as_ref()
}

/// Minimal reader for one `[section] key = value` in the mirror's own `config`.
fn config_value(dg: &Path, section: &str, key: &str) -> Option<String> {
    let raw = fs::read_to_string(dg.join("config")).ok()?;
    let mut in_section = false;
    let mut found = None;
    for line in raw.lines() {
        let line = line.trim();
        if let Some(head) = line.strip_prefix('[') {
            in_section = head.trim_end_matches(']').trim().eq_ignore_ascii_case(section);
            continue;
        }
        if !in_section { continue; }
        let (k, v) = line.split_once('=').map_or((line, "true"), |(k, v)| (k.trim(), v.trim()));
        if k.eq_ignore_ascii_case(key) { found = Some(v.trim_matches('"').to_owned()); }
    }
    found
}

/// A Git lock file: created exclusively, removed on drop unless renamed into place.
struct LockFile { path: PathBuf, file: fs::File, done: bool }

impl LockFile {
    fn acquire(path: &Path, timeout: Duration) -> Result<Self> {
        let start = Instant::now();
        let mut wait = Duration::from_millis(1);
        loop {
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(file) => return Ok(Self { path: path.to_path_buf(), file, done: false }),
                Err(e) if e.kind() == ErrorKind::AlreadyExists && start.elapsed() < timeout => {
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_millis(50));
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    return Err(anyhow!("unable to create '{}': File exists (another Git process seems to be running)", path.display()));
                }
                Err(e) => return Err(e).with_context(|| format!("unable to create '{}'", path.display())),
            }
        }
    }

    fn commit(mut self, target: &Path) -> Result<()> {
        self.file.flush()?;
        fs::rename(&self.path, target).with_context(|| format!("cannot rename {} into place", self.path.display()))?;
        self.done = true;
        Ok(())
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        if !self.done { let _ = fs::remove_file(&self.path); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dg: &Path, args: &[&str]) -> String {
        let out = crate::git::clean_git_cmd().arg("--git-dir").arg(dg).args(args)
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@e").env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@e")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    struct Tmp(PathBuf);
    impl Drop for Tmp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn repo() -> (Tmp, PathBuf, GitOid, GitOid) {
        let tmp = Tmp(std::env::temp_dir().join(format!("layr-git-refs-{}", uuid::Uuid::now_v7())));
        let dg = tmp.0.join("r.git");
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&dg).status().unwrap().success());
        let tree = git(&dg, &["mktree"]);
        let a = git(&dg, &["commit-tree", &tree, "-m", "a"]);
        let b = git(&dg, &["commit-tree", &tree, "-p", &a, "-m", "b"]);
        (tmp, dg, GitOid::from_hex(&a).unwrap(), GitOid::from_hex(&b).unwrap())
    }

    /// Reads match `for-each-ref` and writes are visible to Git for loose and packed refs.
    #[test]
    fn files_backend_matches_git_for_loose_and_packed_refs() {
        let (_tmp, dg, a, b) = repo();
        git(&dg, &["update-ref", "refs/heads/packed", &a.to_string()]);
        git(&dg, &["update-ref", "refs/tags/t", &a.to_string()]);
        git(&dg, &["pack-refs", "--all"]);
        git(&dg, &["update-ref", "refs/heads/loose/x", &b.to_string()]);
        git(&dg, &["symbolic-ref", "refs/heads/sym", "refs/heads/packed"]);
        let expected: BTreeMap<String, String> = git(&dg, &["for-each-ref", "--format=%(refname) %(objectname)"])
            .lines().filter_map(|l| l.split_once(' ')).map(|(n, o)| (n.to_owned(), o.to_owned())).collect();
        assert_eq!(read_refs(&dg, &[]).unwrap(), expected);
        assert_eq!(read_refs(&dg, &["refs/heads/loose"]).unwrap().len(), 1);
        assert_eq!(read_refs(&dg, &["refs/heads/packed", "refs/tags/"]).unwrap().len(), 2);
        assert_eq!(resolve_ref(&dg, "refs/heads/sym").unwrap(), Some(a.to_string()));

        // CAS mismatch is refused and leaves no lock behind.
        assert!(cas_update(&dg, "refs/heads/packed", Some(b), b).is_err());
        assert!(cas_update(&dg, "refs/heads/new", Some(b), a).is_err());
        assert!(cas_update(&dg, "refs/heads/loose", Some(b), GitOid::ZERO).is_err(), "D/F conflict with loose/x");
        assert!(cas_update(&dg, "refs/heads/packed/sub", Some(b), GitOid::ZERO).is_err(), "D/F conflict with packed ref");
        assert!(!dg.join("refs/heads/packed.lock").exists());

        cas_update(&dg, "refs/heads/packed", Some(b), a).unwrap();
        cas_update(&dg, "refs/heads/new", Some(a), GitOid::ZERO).unwrap();
        assert_eq!(git(&dg, &["rev-parse", "refs/heads/packed"]), b.to_string());
        assert_eq!(git(&dg, &["rev-parse", "refs/heads/new"]), a.to_string());

        // Deleting a ref that is both packed and loose removes both; the tag's packed line survives.
        cas_update(&dg, "refs/heads/packed", None, b).unwrap();
        cas_update(&dg, "refs/heads/loose/x", None, b).unwrap();
        assert!(!dg.join("refs/heads/loose").exists(), "emptied ref directory is pruned");
        assert!(dg.join("refs/heads").is_dir());
        let left = git(&dg, &["for-each-ref", "--format=%(refname)"]);
        assert_eq!(left.lines().collect::<Vec<_>>(), ["refs/heads/new", "refs/tags/t"].to_vec());
        assert!(fs::read_to_string(dg.join("packed-refs")).unwrap().contains(" refs/tags/t"));
        fs::remove_file(dg.join("refs/heads/sym")).unwrap();
        git(&dg, &["fsck", "--no-progress"]);
    }

    /// A held Git lock makes the update fail instead of racing a native Git command.
    #[test]
    fn held_ref_lock_fails_closed() {
        let (_tmp, dg, a, _b) = repo();
        fs::write(dg.join("refs/heads/busy.lock"), "").unwrap();
        let err = cas_update(&dg, "refs/heads/busy", Some(a), GitOid::ZERO).unwrap_err();
        assert!(format!("{err:#}").contains("File exists"), "{err:#}");
        assert!(dg.join("refs/heads/busy.lock").exists(), "a foreign lock is never removed");
    }

    #[test]
    fn reftable_is_refused() {
        let (_tmp, dg, _a, _b) = repo();
        ensure_files_backend(&dg).unwrap();
        fs::write(dg.join("config"), "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefStorage = reftable\n").unwrap();
        assert!(ensure_files_backend(&dg).is_err());
    }
}
