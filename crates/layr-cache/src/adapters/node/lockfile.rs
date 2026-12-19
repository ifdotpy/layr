//! What decides a Node install: the lockfiles and manifests from the workspace root down to the
//! cache, read without following links, and the record of the installed lockfile that the
//! package manager keeps in `node_modules`.

use anyhow::{bail, Context, Result};
use layr_objects::{git_hash, GitObjKind, GitOid};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapters::registry::cache_ancestor_dirs;

/// Prefix of the identity of an install without a lockfile.
pub(crate) const NO_LOCKFILE_SENTINEL: &str = "none";

/// Read a legacy pre-2.15 `.layr-lockfile.blake3` sidecar (regular file only).
pub(crate) fn legacy_lockfile_sidecar(dir: &Path) -> Option<String> {
    let p = dir.join(".layr-lockfile.blake3");
    fs::symlink_metadata(&p).ok().filter(|m| m.is_file())
        .and_then(|_| fs::read_to_string(&p).ok())
        .map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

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

/// The v3 identity (lockfiles + manifests + manager), legacy 2.15.x lockfile-only digest (or
/// `"none"`), unhashed legacy file OIDs (`package.json`, `pnpm-workspace.yaml`,
/// `npm-shrinkwrap.json`) along ancestor dirs, and the nearest lockfile.
struct NodeInputs {
    v3_id: String,
    legacy_id: String,
    has_manifests: bool,
    unhashed_legacy_oids: BTreeMap<String, Option<GitOid>>,
    nearest: Option<Lock>,
}

/// Verified install identity and unhashed legacy file OIDs (`package.json`, `pnpm-workspace.yaml`,
/// `npm-shrinkwrap.json`) for legacy compatibility checks. `self_verified` is true only when
/// `modules_dir` itself carried and matched an exact in-tree lockfile record (`.package-lock.json`,
/// `.pnpm/lock.yaml`, or Yarn 1 `.yarn-integrity`).
pub(crate) struct StagedInstall {
    pub v3_id: String,
    pub legacy_id: String,
    pub has_manifests: bool,
    pub unhashed_legacy_oids: BTreeMap<String, Option<GitOid>>,
    pub self_verified: bool,
}

/// Lockfiles counted by 2.15.x (`npm-shrinkwrap.json` was added in v3).
const LEGACY_LOCKFILES: &[&str] = &["pnpm-lock.yaml", "package-lock.json", "yarn.lock", "bun.lock", "bun.lockb"];

/// Compute v3 and legacy 2.15.x install identities in one file pass. Fails when an input is not a
/// regular file, or when one directory holds the lockfiles of two managers.
fn inputs(alias: &str, root: &Path, rel: Option<&Path>) -> Result<NodeInputs> {
    let (mut hasher, mut legacy_hasher) = (blake3::Hasher::new(), blake3::Hasher::new());
    let (mut nearest, mut found_legacy, mut has_manifests) = (None, false, false);
    let mut unhashed_legacy_oids = BTreeMap::new();
    for (prefix, dir) in cache_ancestor_dirs(root, rel)? {
        let mut level: Option<Lock> = None;
        for name in LOCKFILES.iter().map(|(name, ..)| *name).chain(MANIFESTS.iter().copied()) {
            let unhashed_in_legacy = !LEGACY_LOCKFILES.contains(&name);
            let path = dir.join(name);
            let bytes = match fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() => fs::read(&path).with_context(|| format!("read {}", path.display()))?,
                Ok(_) => bail!("{} is not a regular file", path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if unhashed_in_legacy { unhashed_legacy_oids.insert(format!("{prefix}{name}"), None); }
                    continue;
                }
                Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
            };
            let parts = [prefix.as_bytes(), name.as_bytes(), &[0], &(bytes.len() as u64).to_le_bytes(), &bytes];
            for part in parts { hasher.update(part); }
            if !unhashed_in_legacy {
                found_legacy = true;
                for part in parts { legacy_hasher.update(part); }
            } else {
                unhashed_legacy_oids.insert(format!("{prefix}{name}"), Some(git_hash(GitObjKind::Blob, &bytes)));
            }
            let Some(&(_, manager, record)) = LOCKFILES.iter().find(|(lock, ..)| *lock == name) else {
                has_manifests = true;
                continue;
            };
            match &level {
                Some(found) if found.manager != manager => bail!("ambiguous lockfiles: {} holds lockfiles of {} and {manager}", dir.display(), found.manager),
                Some(_) => {}
                None => level = Some(Lock { path, manager, record, bytes }),
            }
        }
        nearest = level.or(nearest);
    }
    let id = hex::encode(hasher.finalize().as_bytes());
    let v3_id = if nearest.is_some() { id } else { format!("{NO_LOCKFILE_SENTINEL}:{alias}:{id}") };
    let legacy_id = if found_legacy { hex::encode(legacy_hasher.finalize().as_bytes()) } else { NO_LOCKFILE_SENTINEL.to_owned() };
    Ok(NodeInputs { v3_id, legacy_id, has_manifests, unhashed_legacy_oids, nearest })
}

/// The manager of the lockfile nearest to the cache at `rel`, and that lockfile, as the identity
/// finds them.
pub(crate) fn nearest_lock(root: &Path, rel: Option<&Path>) -> Result<Option<(&'static str, PathBuf)>> {
    Ok(inputs("", root, rel)?.nearest.map(|lock| (lock.manager, lock.path)))
}

#[cfg(test)]
pub(crate) fn install_identity(alias: &str, root: &Path, rel: Option<&Path>) -> Result<String> {
    Ok(inputs(alias, root, rel)?.v3_id)
}

/// Record checks made in one save batch, by lockfile: the record beside a workspace root's
/// lockfile covers every package cache below it, so it is read once. A batch assumes no install
/// runs while it saves.
#[derive(Default)]
pub struct InstallChecks(HashMap<PathBuf, bool>);

/// `(v3_id, legacy_id)` for the cache at `rel` when its package manager's install record matches
/// the nearest lockfile.
pub fn installed(alias: &str, root: &Path, rel: &Path, checks: &mut InstallChecks) -> Option<(String, String)> {
    let parsed = inputs(alias, root, Some(rel)).ok()?;
    let Some(lock) = parsed.nearest else { return Some((parsed.v3_id, parsed.legacy_id)) };
    let path = lock.path.clone();
    checks.0.entry(path).or_insert_with(|| lock.recorded_in(None).is_some()).then_some((parsed.v3_id, parsed.legacy_id))
}

/// Verify an unpacked/staged `modules_dir` against the workspace lockfile (used when restoring a
/// legacy 2.15.x row that lacks `ORIGIN_VERSION` evidence). Validates packages belonging to `rel`
/// strictly inside `modules_dir`, and refuses lockless legacy rows when manifests exist.
pub(crate) fn installed_at(alias: &str, root: &Path, rel: &Path, modules_dir: &Path) -> Option<StagedInstall> {
    let parsed = inputs(alias, root, Some(rel)).ok()?;
    let Some(lock) = parsed.nearest else {
        return (!parsed.has_manifests).then_some(StagedInstall {
            v3_id: parsed.v3_id, legacy_id: parsed.legacy_id,
            has_manifests: parsed.has_manifests, unhashed_legacy_oids: parsed.unhashed_legacy_oids,
            self_verified: false,
        });
    };
    let lock_dir = lock.path.parent().unwrap_or(Path::new(""));
    let cache_abs = root.join(rel);
    let under_lock = cache_abs.strip_prefix(lock_dir).ok()?;
    let cache_prefix = layr_objects::fsutil::normalize_rel_path(under_lock, false)?;
    let self_verified = lock.recorded_in(Some((&cache_prefix, modules_dir)))?;
    Some(StagedInstall {
        v3_id: parsed.v3_id, legacy_id: parsed.legacy_id,
        has_manifests: parsed.has_manifests, unhashed_legacy_oids: parsed.unhashed_legacy_oids,
        self_verified,
    })
}

/// Walk intermediate components of `rel` under `base` with `symlink_metadata`, rejecting any
/// intermediate symlink or non-directory, and return the final leaf path.
fn resolve_contained_path(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.contains('\0') { return None; }
    let comps: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() || comps.iter().any(|&c| c == "." || c == "..") { return None; }
    let mut cur = base.to_path_buf();
    for &c in &comps[..comps.len() - 1] {
        cur.push(c);
        if !fs::symlink_metadata(&cur).ok()?.is_dir() { return None; }
    }
    cur.push(comps[comps.len() - 1]);
    Some(cur)
}

/// Read `rel` under `base`, verifying every intermediate component is a real directory (never a
/// symlink) and the leaf is a regular file.
fn read_contained_file(base: &Path, rel: &str) -> Option<Vec<u8>> {
    let cur = resolve_contained_path(base, rel)?;
    fs::symlink_metadata(&cur).ok().filter(|m| m.is_file()).and_then(|_| fs::read(&cur).ok())
}

impl Lock {
    /// Returns `Some(self_verified)` when the install matches the lockfile, where `self_verified`
    /// is true only when `staged`'s own `modules_dir` held and matched an exact in-tree record.
    fn recorded_in(&self, staged: Option<(&str, &Path)>) -> Option<bool> {
        let Some(record) = self.record else { return Some(false) };
        let dir = self.path.parent().unwrap_or(Path::new(""));
        let (record_base, in_staged) = match staged {
            Some(("node_modules", m)) => (m.to_path_buf(), true),
            _ => (dir.join("node_modules"), false),
        };
        let read = || read_contained_file(&record_base, record);
        match self.manager {
            "pnpm" => read().is_some_and(|installed| pnpm_installed(&self.bytes, &installed)).then_some(in_staged),
            "npm" => read().is_some_and(|installed| npm_installed(dir, staged, &self.bytes, &installed)).then_some(in_staged),
            _ => yarn_installed(&self.bytes, read).map(|checked| checked && in_staged),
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

fn split_node_modules(path: &str) -> Option<(&str, &str)> {
    path.strip_prefix("node_modules/").map(|rest| ("", rest))
        .or_else(|| path.split_once("/node_modules/"))
}

/// An optional package omitted from npm's hidden lockfile must be genuinely absent on disk (with no
/// symlinked parent dirs) or, if present, match the lockfile's recorded version/link.
fn npm_optional_absent_or_installed(
    dir: &Path, staged: Option<(&str, &Path)>, lock: &Map<String, Value>, path: &str, want: &Value,
) -> bool {
    let leaf = match staged {
        Some((cache_prefix, modules_dir)) => {
            let pfx = format!("{cache_prefix}/");
            let Some(rest) = path.strip_prefix(&pfx) else { return true };
            Some((modules_dir, rest))
        }
        None => None,
    };
    let (base, rel) = match leaf {
        Some((m, rest)) => (m.to_path_buf(), rest),
        None => match split_node_modules(path) {
            Some((prefix, rest)) => (dir.join(prefix).join("node_modules"), rest),
            None => (dir.to_path_buf(), path),
        },
    };
    if rel.contains('\0') { return false; }
    let comps: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() || comps.iter().any(|&c| c == "." || c == "..") { return false; }
    let mut cur = base;
    for &c in &comps[..comps.len() - 1] {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            _ => return false,
        }
    }
    cur.push(comps[comps.len() - 1]);
    match fs::symlink_metadata(&cur) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Ok(_) => npm_package_installed(dir, leaf, lock, path, want),
        Err(_) => false,
    }
}

/// npm's hidden lockfile lists what is installed: every package of the lockfile with the same
/// version and source, except optional packages it skipped. `npm install --package-lock-only`
/// rewrites it without installing, so each listed package must also be installed (see
/// [`npm_package_installed`]). Two packages of one version from different sources look the same.
fn npm_installed(dir: &Path, staged: Option<(&str, &Path)>, lock: &[u8], hidden: &[u8]) -> bool {
    fn packages(v: &Value) -> Option<&Map<String, Value>> { v.get("packages")?.as_object() }
    let (Some(lock), Some(hidden)) = (json(lock), json(hidden)) else { return false };
    let (Some(lock), Some(hidden)) = (packages(&lock), packages(&hidden)) else { return false };
    let installed = |(path, _): &(&String, &Value)| split_node_modules(path).is_some();
    let same = |a: &Value, b: &Value| ["version", "resolved", "integrity", "link"].iter().all(|f| a.get(f) == b.get(f));
    let prefix = staged.map(|(p, _)| format!("{p}/"));
    hidden.iter().filter(installed).all(|(p, got)| {
        if !lock.contains_key(p) { return false; }
        match (&prefix, staged) {
            (Some(pfx), Some((_, m))) => match p.strip_prefix(pfx.as_str()) {
                Some(rest) => npm_package_installed(dir, Some((m, rest)), lock, p, got),
                None => true, // Belongs to a sibling cache directory outside this staged tree.
            },
            _ => npm_package_installed(dir, None, lock, p, got),
        }
    }) && lock.iter().filter(installed).all(|(p, want)| match hidden.get(p) {
        Some(got) => same(want, got),
        None => want.get("optional") == Some(&true.into()) && npm_optional_absent_or_installed(dir, staged, lock, p, want),
    })
}

/// A package at `path` below `dir` (or mapped via `(modules_dir, rest)` when verifying a staged
/// cache) is installed as recorded: a real directory whose manifest has the recorded version, or a
/// link resolving from its logical workspace path to the recorded target inside `dir`.
fn npm_package_installed(dir: &Path, staged_leaf: Option<(&Path, &str)>, lock: &Map<String, Value>, path: &str, got: &Value) -> bool {
    let normal_rel = |p: &str| !p.contains('\0') && Path::new(p).components().all(|c| matches!(c, std::path::Component::Normal(_)));
    if !normal_rel(path) { return false; }
    let version = |at: &Path| {
        let pkg = at.join("package.json");
        fs::symlink_metadata(&pkg).ok().filter(|m| m.is_file()).and_then(|_| fs::read(&pkg).ok()).and_then(|b| json(&b)).map(|m| m.get("version").cloned())
    };
    let logical = dir.join(path);
    let Some(at) = (match staged_leaf {
        Some((m, rest)) => resolve_contained_path(m, rest),
        None => match split_node_modules(path) {
            // On FUSE lines `.../node_modules` itself may be a Layr managed symlink; check containment inside it.
            Some((prefix, rest)) => resolve_contained_path(&dir.join(prefix).join("node_modules"), rest),
            None => resolve_contained_path(dir, path),
        },
    }) else { return false };
    if got.get("link") != Some(&true.into()) {
        return fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir()) && version(&at) == Some(got.get("version").cloned());
    }
    let (Some(target), Ok(link), Ok(canon_dir)) = (got.get("resolved").and_then(Value::as_str), fs::read_link(&at), fs::canonicalize(dir)) else { return false };
    let (actual, want) = (super::lexical_join(logical.parent().unwrap_or(dir), &link), super::lexical_join(dir, Path::new(target)));
    let same = fs::canonicalize(&actual).ok().zip(fs::canonicalize(&want).ok())
        .is_some_and(|(a, w)| a == w && w.starts_with(&canon_dir));
    same && version(&want).is_some_and(|v| lock.get(target).is_none_or(|t| t.get("version").cloned() == v))
}

/// Yarn 1 marks its lockfile with a header comment and records each lockfile pattern with its
/// resolved source in `.yarn-integrity`. Yarn Berry starts its lockfile with a `__metadata` block
/// holding the lockfile version, writes every stanza field as `key: value`, and keeps no comparable
/// record. Any other lockfile is not recognized.
/// Returns `Some(true)` for Yarn 1 verified against `.yarn-integrity`, `Some(false)` for Yarn
/// Berry (which keeps no comparable record), and `None` for invalid or mismatched lockfiles.
fn yarn_installed(lock: &[u8], record: impl FnOnce() -> Option<Vec<u8>>) -> Option<bool> {
    let Ok(lock) = std::str::from_utf8(lock) else { return None };
    let comment = |l: &&str| l.starts_with('#') || l.trim().is_empty();
    let classic = lock.lines().take_while(comment).any(|l| l == "# yarn lockfile v1");
    let mut body = lock.lines().skip_while(comment);
    let berry = body.next() == Some("__metadata:")
        && body.take_while(|l| l.starts_with("  ")).any(|l| l.strip_prefix("  version: ").is_some_and(|v| v.parse::<u32>().is_ok()))
        && lock.lines().filter_map(|l| l.strip_prefix("  ")).filter(|f| !f.starts_with(' '))
            .all(|f| f.split_once(':').is_some_and(|(key, _)| !key.contains(' ')));
    match (classic, berry) {
        (false, true) => Some(false),
        (true, false) => record().and_then(|r| json(&r)).is_some_and(|r| yarn_classic_installed(lock, &r)).then_some(true),
        _ => None,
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

pub(super) fn verify_lockfile(
    alias: &str,
    new_root: &Path,
    cache_rel_path: &str,
    origin: Option<&crate::adapters::CacheOriginMeta>,
) -> Result<()> {
    let rel = (!cache_rel_path.is_empty()).then(|| Path::new(cache_rel_path));
    let parsed = inputs(alias, new_root, rel)?;
    let short = |s: &str| s[..s.floor_char_boundary(s.len().min(17))].to_owned();
    let is_legacy = origin.is_some_and(|m| m.version < crate::adapters::ORIGIN_VERSION && m.install_identity.is_none())
        && crate::adapters::legacy_rows_enabled();
    if is_legacy {
        let recorded = origin.and_then(|m| m.lockfile_hash.as_deref())
            .context("node_modules cache missing recorded lockfile hash")?;
        if recorded == NO_LOCKFILE_SENTINEL && parsed.has_manifests {
            bail!("node_modules lockfile stale: legacy lockless cache cannot verify package manifests");
        }
        if recorded != parsed.legacy_id && recorded != parsed.v3_id {
            bail!("node_modules lockfile stale: legacy lockfile changed (cached={}, workspace={})", short(recorded), short(&parsed.legacy_id));
        }
        return Ok(());
    }
    let recorded = origin.and_then(|m| m.install_identity.as_deref().or(m.lockfile_hash.as_deref()))
        .context("node_modules cache missing recorded lockfile hash")?;
    if recorded != parsed.v3_id {
        bail!("node_modules lockfile stale: lockfiles, manifests or manager changed (cached={}, workspace={})", short(recorded), short(&parsed.v3_id));
    }
    Ok(())
}
