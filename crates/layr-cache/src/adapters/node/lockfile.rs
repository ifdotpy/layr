//! What decides a Node install: the lockfiles and manifests from the workspace root down to the
//! cache, read without following links, and the record of the installed lockfile that the
//! package manager keeps in `node_modules`.

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapters::registry::cache_ancestor_dirs;

/// Prefix of the identity of an install without a lockfile.
pub(super) const NO_LOCKFILE_SENTINEL: &str = "none";

/// Each lockfile, its manager, and the record of the installed lockfile that manager keeps in
/// `node_modules` (Bun keeps none).
const LOCKFILES: &[(&str, &str, Option<&str>)] = &[
    ("pnpm-lock.yaml", "pnpm", Some(".pnpm/lock.yaml")),
    ("npm-shrinkwrap.json", "npm", Some(".package-lock.json")),
    ("package-lock.json", "npm", Some(".package-lock.json")),
    ("yarn.lock", "yarn", Some(".yarn-integrity")),
    ("bun.lock", "bun", None),
    ("bun.lockb", "bun", None),
];

/// Files beside the lockfiles that also decide the install.
const MANIFESTS: &[&str] = &["package.json", "pnpm-workspace.yaml"];

/// The lockfile nearest to the cache, with the bytes the identity hashed.
struct Lock {
    path: PathBuf,
    manager: &'static str,
    record: Option<&'static str>,
    bytes: Vec<u8>,
}

/// The identity of the install at `rel` and its nearest lockfile. That lockfile's manager makes
/// the install, whatever Node alias is declared. Without a lockfile, the declared `alias` names
/// the manager. Fails when an input is not a regular file, or when one directory holds the
/// lockfiles of two managers.
fn inputs(alias: &str, root: &Path, rel: Option<&Path>) -> Result<(String, Option<Lock>)> {
    let mut hasher = blake3::Hasher::new();
    let mut nearest = None;
    for (prefix, dir) in cache_ancestor_dirs(root, rel)? {
        let mut level: Option<Lock> = None;
        for name in LOCKFILES.iter().map(|(name, ..)| *name).chain(MANIFESTS.iter().copied()) {
            let path = dir.join(name);
            let bytes = match fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() => fs::read(&path).with_context(|| format!("read {}", path.display()))?,
                Ok(_) => bail!("{} is not a regular file", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
            };
            for part in [prefix.as_bytes(), name.as_bytes(), &[0], &(bytes.len() as u64).to_le_bytes(), &bytes] {
                hasher.update(part);
            }
            let Some(&(_, manager, record)) = LOCKFILES.iter().find(|(lock, ..)| *lock == name) else { continue };
            match &level {
                Some(found) if found.manager != manager => bail!("ambiguous lockfiles: {} holds lockfiles of {} and {manager}", dir.display(), found.manager),
                Some(_) => {}
                None => level = Some(Lock { path, manager, record, bytes }),
            }
        }
        nearest = level.or(nearest);
    }
    let id = hex::encode(hasher.finalize().as_bytes());
    Ok((if nearest.is_some() { id } else { format!("{NO_LOCKFILE_SENTINEL}:{alias}:{id}") }, nearest))
}

/// The manager of the lockfile nearest to the cache at `rel`, and that lockfile, as the identity
/// finds them.
pub(crate) fn nearest_lock(root: &Path, rel: Option<&Path>) -> Result<Option<(&'static str, PathBuf)>> {
    Ok(inputs("", root, rel)?.1.map(|lock| (lock.manager, lock.path)))
}

pub(crate) fn install_identity(alias: &str, root: &Path, rel: Option<&Path>) -> Result<String> {
    Ok(inputs(alias, root, rel)?.0)
}

/// Record checks made in one save batch, by lockfile: the record beside a workspace root's
/// lockfile covers every package cache below it, so it is read once. A batch assumes no install
/// runs while it saves.
#[derive(Default)]
pub struct InstallChecks(HashMap<PathBuf, bool>);

/// The identity of the install for the cache at `rel`, when the record its manager keeps in the
/// `node_modules` beside the nearest lockfile shows it was made from that lockfile. For a
/// workspace, the root's record covers every package. Without a lockfile, or for a manager that
/// keeps no comparable record (Bun, Yarn Berry), the install is taken as it is.
pub fn installed(alias: &str, root: &Path, rel: &Path, checks: &mut InstallChecks) -> Option<String> {
    let (id, lock) = inputs(alias, root, Some(rel)).ok()?;
    let Some(lock) = lock else { return Some(id) };
    let path = lock.path.clone();
    checks.0.entry(path).or_insert_with(|| lock.recorded_in(None)).then_some(id)
}

/// Verify an unpacked/staged `modules_dir` against the workspace lockfile (used when restoring a
/// legacy 2.15.x row that lacks `ORIGIN_VERSION` evidence).
pub(crate) fn installed_at(alias: &str, root: &Path, rel: &Path, modules_dir: &Path) -> Option<String> {
    let (id, lock) = inputs(alias, root, Some(rel)).ok()?;
    let Some(lock) = lock else { return Some(id) };
    let beside = lock.path.parent().unwrap_or(Path::new("")).join("node_modules");
    let target = (beside == root.join(rel)).then_some(modules_dir);
    lock.recorded_in(target).then_some(id)
}

impl Lock {
    fn recorded_in(&self, modules_dir: Option<&Path>) -> bool {
        let Some(record) = self.record else { return true };
        let dir = self.path.parent().unwrap_or(Path::new(""));
        let read = || {
            let p = modules_dir.map(|d| d.join(record)).unwrap_or_else(|| dir.join("node_modules").join(record));
            fs::symlink_metadata(&p).ok().filter(|m| m.is_file()).and_then(|_| fs::read(&p).ok())
        };
        match self.manager {
            "pnpm" => read().is_some_and(|installed| pnpm_installed(&self.bytes, &installed)),
            "npm" => read().is_some_and(|installed| npm_installed(dir, &self.bytes, &installed)),
            _ => yarn_installed(&self.bytes, read),
        }
    }
}

fn json(bytes: &[u8]) -> Option<Value> { serde_json::from_slice(bytes).ok() }

/// pnpm records the lockfile it installed in `.pnpm/lock.yaml`. A lockfile that also locks pnpm
/// itself or config dependencies starts with `---` and a document whose importers hold only
/// those, followed by the main document; the record is the main one. Any other document boundary
/// is refused. Line endings aside, the record must equal the main document.
fn pnpm_installed(lock: &[u8], record: &[u8]) -> bool {
    let (Ok(lock), Ok(record)) = (std::str::from_utf8(lock), std::str::from_utf8(record)) else { return false };
    let (lock, record) = (lf(lock), lf(record));
    let boundaries = lock.lines().filter(|l| l.strip_prefix("---").is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t']))).count();
    let main = match lock.strip_prefix("---\n").and_then(|l| l.split_once("\n---\n")) {
        Some((env, main)) if boundaries == 2 && pnpm_env_document(env) => main,
        None if boundaries == 0 => &lock,
        _ => return false,
    };
    main.starts_with("lockfileVersion:") && main == record
}

/// The importers of pnpm's environment document list only config dependencies and pnpm itself.
fn pnpm_env_document(doc: &str) -> bool {
    let importers = doc.lines().skip_while(|l| *l != "importers:").skip(1).take_while(|l| l.is_empty() || l.starts_with(' '));
    let mut fields = importers.filter(|l| l.starts_with("    ") && !l.starts_with("     ")).peekable();
    doc.starts_with("lockfileVersion:") && fields.peek().is_some()
        && fields.all(|l| l.starts_with("    configDependencies:") || l.starts_with("    packageManagerDependencies:"))
}

/// `text` with CRLF line endings turned into LF, copied only when it has any.
fn lf(text: &str) -> Cow<'_, str> {
    if text.contains('\r') { Cow::Owned(text.replace("\r\n", "\n")) } else { Cow::Borrowed(text) }
}

/// npm's hidden lockfile lists what is installed: every package of the lockfile with the same
/// version and source, except optional packages it skipped. `npm install --package-lock-only`
/// rewrites it without installing, so each listed package must also be installed (see
/// [`npm_package_installed`]). Two packages of one version from different sources look the same.
fn npm_installed(dir: &Path, lock: &[u8], hidden: &[u8]) -> bool {
    fn packages(v: &Value) -> Option<&Map<String, Value>> { v.get("packages")?.as_object() }
    let (Some(lock), Some(hidden)) = (json(lock), json(hidden)) else { return false };
    let (Some(lock), Some(hidden)) = (packages(&lock), packages(&hidden)) else { return false };
    let installed = |(path, _): &(&String, &Value)| path.contains("node_modules/");
    let same = |a: &Value, b: &Value| ["version", "resolved", "integrity", "link"].iter().all(|f| a.get(f) == b.get(f));
    hidden.iter().filter(installed).all(|(p, got)| lock.contains_key(p) && npm_package_installed(dir, lock, p, got))
        && lock.iter().filter(installed)
            .all(|(p, want)| hidden.get(p).map_or(want.get("optional") == Some(&true.into()), |got| same(want, got)))
}

/// A package at `path` below `dir` is installed as recorded: a directory (not a link) whose
/// manifest has the recorded version, or a link to the recorded target, whose manifest has that
/// target's locked version. A link is followed from where it sits in the workspace, since a restore
/// makes a link that leaves the cache absolute. A missing or unreadable package is not installed.
fn npm_package_installed(dir: &Path, lock: &Map<String, Value>, path: &str, got: &Value) -> bool {
    let normal_rel = |p: &str| !p.contains('\0') && Path::new(p).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !normal_rel(path) { return false; }
    let version = |at: &Path| {
        let pkg = at.join("package.json");
        fs::symlink_metadata(&pkg).ok().filter(|m| m.is_file()).and_then(|_| fs::read(&pkg).ok()).and_then(|b| json(&b)).map(|m| m.get("version").cloned())
    };
    let at = dir.join(path);
    if got.get("link") != Some(&true.into()) {
        return fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) && version(&at) == Some(got.get("version").cloned());
    }
    let (Some(target), Ok(link), Ok(canon_dir)) = (got.get("resolved").and_then(Value::as_str), fs::read_link(&at), fs::canonicalize(dir)) else { return false };
    let (actual, want) = (super::lexical_join(at.parent().unwrap_or(dir), &link), super::lexical_join(dir, Path::new(target)));
    let same = fs::canonicalize(&actual).ok().zip(fs::canonicalize(&want).ok())
        .is_some_and(|(a, w)| a == w && w.starts_with(&canon_dir));
    same && version(&want).is_some_and(|v| lock.get(target).is_none_or(|t| t.get("version").cloned() == v))
}

/// Yarn 1 marks its lockfile with a header comment and records each lockfile pattern with its
/// resolved source in `.yarn-integrity`. Yarn Berry starts its lockfile with a `__metadata` block
/// holding the lockfile version, writes every stanza field as `key: value`, and keeps no comparable
/// record. Any other lockfile is not recognized.
fn yarn_installed(lock: &[u8], record: impl FnOnce() -> Option<Vec<u8>>) -> bool {
    let Ok(lock) = std::str::from_utf8(lock) else { return false };
    let comment = |l: &&str| l.starts_with('#') || l.trim().is_empty();
    let classic = lock.lines().take_while(comment).any(|l| l == "# yarn lockfile v1");
    let mut body = lock.lines().skip_while(comment);
    let berry = body.next() == Some("__metadata:")
        && body.take_while(|l| l.starts_with("  ")).any(|l| l.strip_prefix("  version: ").is_some_and(|v| v.parse::<u32>().is_ok()))
        && lock.lines().filter_map(|l| l.strip_prefix("  ")).filter(|f| !f.starts_with(' '))
            .all(|f| f.split_once(':').is_some_and(|(key, _)| !key.contains(' ')));
    match (classic, berry) {
        (false, true) => true,
        (true, false) => record().and_then(|r| json(&r)).is_some_and(|r| yarn_classic_installed(lock, &r)),
        _ => false,
    }
}

/// Each pattern of a Yarn 1 lockfile, once, with its stanza's one `resolved` source, is in the
/// record, and the record holds nothing else. A field outside a stanza, a nested line outside a
/// block, or a malformed line or string is not recognized.
fn yarn_classic_installed(lock: &str, record: &Value) -> bool {
    let Some(recorded) = record.get("lockfileEntries").and_then(Value::as_object) else { return false };
    let recorded_as = |patterns: &[Cow<str>], resolved: &Option<Cow<str>>| {
        patterns.iter().all(|p| recorded.get(p.as_ref()).and_then(Value::as_str) == Some(resolved.as_deref().unwrap_or("")))
    };
    let mut seen = HashSet::new();
    let (mut patterns, mut resolved, mut block) = (Vec::new(), None, false);
    for line in lock.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
        if line.starts_with("    ") {
            if !block { return false; }
        } else if let Some(field) = line.strip_prefix("  ") {
            block = field.ends_with(':');
            if patterns.is_empty() || !block && field.split_once(' ').is_none_or(|(_, v)| v.is_empty()) { return false; }
            if let Some(source) = field.strip_prefix("resolved ") {
                if resolved.is_some() { return false; }
                let Some(source) = yarn_string(source) else { return false };
                resolved = Some(source);
            }
        } else {
            let Some(next) = line.strip_suffix(':').and_then(yarn_patterns) else { return false };
            if !recorded_as(&patterns, &resolved) || !next.iter().all(|p| seen.insert(p.clone())) { return false; }
            (patterns, resolved, block) = (next, None, false);
        }
    }
    recorded_as(&patterns, &resolved) && seen.len() == recorded.len()
}

/// The patterns of a Yarn 1 stanza header, split at commas outside quoted strings (Yarn quotes
/// every pattern that holds one).
fn yarn_patterns(header: &str) -> Option<Vec<Cow<'_, str>>> {
    let (mut quoted, mut escaped) = (false, false);
    let split = |c: char| {
        let comma = c == ',' && !quoted;
        (quoted, escaped) = (quoted ^ (c == '"' && !escaped), quoted && !escaped && c == '\\');
        comma
    };
    header.split(split).map(|p| yarn_string(p.trim())).collect()
}

/// A Yarn 1 string: bare, or quoted with JSON escapes, decoded only when it has any. `None` for a
/// quoted string that does not end at its closing quote.
fn yarn_string(s: &str) -> Option<Cow<'_, str>> {
    let Some(quoted) = s.strip_prefix('"') else { return Some(Cow::Borrowed(s)) };
    match quoted.strip_suffix('"') {
        Some(inner) if !inner.contains(['"', '\\']) => Some(Cow::Borrowed(inner)),
        _ => serde_json::from_str(s).ok().map(Cow::Owned),
    }
}

pub(super) fn verify_lockfile(alias: &str, new_root: &Path, cache_rel_path: &str, recorded: Option<&str>) -> Result<()> {
    let recorded = recorded.context("node_modules cache missing recorded lockfile hash")?;
    let rel = (!cache_rel_path.is_empty()).then(|| Path::new(cache_rel_path));
    let current = install_identity(alias, new_root, rel)?;
    if recorded != current {
        let short = |s: &str| s[..s.floor_char_boundary(s.len().min(17))].to_owned();
        bail!("node_modules lockfile stale: lockfiles, manifests or manager changed (cached={}, workspace={})", short(recorded), short(&current));
    }
    Ok(())
}
