//! In-process reads and compare-and-swap updates of refs in Layr's line Git mirrors.
//!
//! Layr mirrors public refs into every line's `.git/`. Spawning `git` once or more per line
//! made `close`, `land`, `snap` on `main` and every other ref fan-out cost O(lines) processes.
//! [`MirrorGit`] speaks Git's `files` ref backend directly and follows Git's lock protocol:
//! `<ref>.lock` and `packed-refs.lock` are created exclusively, a deletion holds both (in that
//! order) until the loose ref, its reflog and its packed entry are gone, and held locks are
//! removed on SIGINT and SIGTERM. Anything this module does not fully understand fails closed:
//! a non-`files` or unknown repository format, a symlink anywhere under `refs/` or `logs/`, and
//! a ref whose on-disk name differs from the requested one only by case or normalization (on a
//! case-insensitive filesystem, `refs/heads/foo` would otherwise open `refs/heads/Foo`).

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

/// Extensions whose meaning this module honors: anything else fails closed.
const KNOWN_EXTENSIONS: &[&str] = &["noop", "preciousobjects", "partialclone", "worktreeconfig", "relativeworktrees"];

/// A validated `files`-backend Git directory of a Layr line mirror.
pub(crate) struct MirrorGit<'a> {
    dg: &'a Path,
    /// `core.logAllRefUpdates`, resolved against `core.bare` as Git does.
    log_mode: LogMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogMode { Never, Branches, Always }

/// Where an exact on-disk path stands. `Folded` means the filesystem resolves the name to an
/// entry spelled differently (case or Unicode normalization); `UnderFile` means an ancestor is a file.
enum Entry { Missing, File, Dir, Folded(PathBuf), UnderFile }

enum Loose { Oid(String), Symbolic(String), Broken }

impl<'a> MirrorGit<'a> {
    /// Fail closed unless `dg` is a plain `files`-backend repository this module can edit.
    pub(crate) fn open(dg: &'a Path) -> Result<Self> {
        if dg.join("commondir").symlink_metadata().is_ok() { bail!("{} is a linked worktree Git directory", dg.display()); }
        if dg.join("reftable").symlink_metadata().is_ok() { bail!("unsupported reftable ref storage in {}", dg.display()); }
        let config = dg.join("config");
        if !fs::symlink_metadata(&config).with_context(|| format!("cannot read {}", config.display()))?.is_file() {
            bail!("{} is not a regular file", config.display());
        }
        let entries = parse_config(&fs::read(&config).with_context(|| format!("cannot read {}", config.display()))?)
            .with_context(|| format!("cannot parse {}", config.display()))?;
        let last = |section: &str, key: &str| entries.iter().rev().find(|(s, k, _)| s == section && k == key).map(|(_, _, v)| v.as_str());
        if entries.iter().any(|(s, _, _)| s == "include" || s.starts_with("includeif")) {
            bail!("{} uses config includes", config.display());
        }
        match last("core", "repositoryformatversion").unwrap_or("0").trim() {
            "0" | "1" => {}
            v => bail!("unsupported core.repositoryformatversion {v} in {}", config.display()),
        }
        for (_, key, value) in entries.iter().filter(|(s, _, _)| s == "extensions") {
            let ok = match key.as_str() {
                "refstorage" => value.eq_ignore_ascii_case("files"),
                "objectformat" => value.eq_ignore_ascii_case("sha1"),
                k => KNOWN_EXTENSIONS.contains(&k),
            };
            if !ok { bail!("unsupported extensions.{key} = {value} in {}", config.display()); }
        }
        let bare = last("core", "bare").map(config_bool).transpose()?.unwrap_or(false);
        let log_mode = match last("core", "logallrefupdates") {
            Some(v) if v.eq_ignore_ascii_case("always") => LogMode::Always,
            Some(v) => if config_bool(v)? { LogMode::Branches } else { LogMode::Never },
            None if bare => LogMode::Never,
            None => LogMode::Branches,
        };
        Ok(Self { dg, log_mode })
    }

    pub(crate) fn dir(&self) -> &Path { self.dg }

    /// Same result as `git symbolic-ref -q HEAD`: the branch `HEAD` names, or `None` when
    /// detached. A `HEAD` Git would reject fails closed.
    pub(crate) fn head_target(&self) -> Result<Option<String>> {
        let bad = || anyhow!("cannot read Git HEAD in {}", self.dg.display());
        if !matches!(self.entry("HEAD")?, Entry::File) { return Err(bad()); }
        let raw = fs::read(self.dg.join("HEAD")).map_err(|_| bad())?;
        let raw = std::str::from_utf8(&raw).map_err(|_| bad())?.trim_end();
        if let Some(target) = raw.strip_prefix("ref:") {
            let target = target.trim_start();
            validate_strict_git_ref_name(target).map_err(|_| bad())?;
            return Ok(Some(target.to_owned()));
        }
        parse_oid(raw).map(|_| None).ok_or_else(bad)
    }

    /// Same result as `git for-each-ref --format='%(refname) %(objectname)' <scopes>`: an empty
    /// `scopes` lists every ref, otherwise each scope is an exact ref name or a ref directory.
    /// Loose refs are read before `packed-refs`, so a concurrent `git pack-refs` never hides one.
    pub(crate) fn read_refs(&self, scopes: &[&str]) -> Result<BTreeMap<String, String>> {
        let roots: Vec<&str> = if scopes.is_empty() { vec!["refs"] } else { scopes.iter().map(|s| s.trim_end_matches('/')).collect() };
        let mut loose = BTreeMap::new();
        for root in &roots {
            if !(*root == "refs" || validate_strict_git_ref_name(root).is_ok()) { continue; }
            match self.entry(root)? {
                Entry::File | Entry::Dir => self.collect_loose(root, &mut loose)?,
                Entry::Missing | Entry::Folded(_) | Entry::UnderFile => {}
            }
        }
        let in_scope = |name: &str| roots.iter().any(|r| name == *r || name.strip_prefix(r).is_some_and(|rest| rest.starts_with('/')));
        let mut out: BTreeMap<String, String> = self.read_packed()?.into_iter().filter(|(n, _)| in_scope(n)).collect();
        for (name, value) in loose {
            match value {
                Loose::Oid(oid) => { out.insert(name, oid); }
                Loose::Symbolic(target) => match self.resolve_ref(&target)? {
                    Some(oid) => { out.insert(name, oid); }
                    None => { out.remove(&name); }
                },
                Loose::Broken => { out.remove(&name); }
            }
        }
        Ok(out)
    }

    /// The commit a ref names, following symbolic refs; `None` when absent, broken, or only
    /// present under a differently spelled name.
    pub(crate) fn resolve_ref(&self, name: &str) -> Result<Option<String>> {
        let mut name = name.to_owned();
        for _ in 0..5 {
            if validate_strict_git_ref_name(&name).is_err() { return Ok(None); }
            match self.read_loose(&name)? {
                Some(Loose::Oid(oid)) => return Ok(Some(oid)),
                Some(Loose::Symbolic(target)) => name = target,
                Some(Loose::Broken) => return Ok(None),
                None => return Ok(self.read_packed()?.remove(&name)),
            }
        }
        Ok(None)
    }

    /// Apply mirror edits `(name, new, old)`, each its own compare-and-swap, so one contended or
    /// conflicting ref never blocks unrelated updates. An empty `old` with a `new` value creates.
    pub(crate) fn apply_edits<'e>(&self, edits: impl IntoIterator<Item = (&'e str, Option<&'e str>, &'e str)>) {
        for (name, new, old) in edits {
            let edit = || -> Result<()> {
                let old = if old.is_empty() && new.is_some() { GitOid::ZERO } else { parse_oid(old).context("invalid old object id")? };
                let new = new.map(|n| parse_oid(n).context("invalid new object id")).transpose()?;
                self.cas_update(name, new, old)
            };
            if let Err(e) = edit() { eprintln!("warning: cannot mirror {name} in {}: {e:#}", self.dg.display()); }
        }
    }

    /// One `update <name> <new> <old>` of `git update-ref --no-deref --stdin`: `new = None`
    /// deletes and `old = ZERO` requires the ref to be absent. Hooks never run.
    pub(crate) fn cas_update(&self, name: &str, new: Option<GitOid>, old: GitOid) -> Result<()> {
        validate_strict_git_ref_name(name)?;
        if new == Some(GitOid::ZERO) { bail!("refusing to write a zero object id to '{name}'"); }
        let out = self.cas_update_inner(name, new, old);
        // Like Git, never leave directories created for a lock behind after a refusal.
        if out.is_err() { remove_empty_parents(self.dg, name); }
        out
    }

    fn cas_update_inner(&self, name: &str, new: Option<GitOid>, old: GitOid) -> Result<()> {
        let log_rel = format!("logs/{name}");
        for rel in [name, log_rel.as_str()] {
            match self.entry(rel)? {
                Entry::Folded(p) => bail!("cannot lock ref '{name}': {} differs only by case or normalization", p.display()),
                Entry::UnderFile => bail!("cannot lock ref '{name}': a parent of '{rel}' is a file"),
                Entry::Dir if rel != name => bail!("cannot lock ref '{name}': '{rel}' is a directory"),
                _ => {}
            }
        }
        let path = self.dg.join(name);
        let mut lock = LockFile::acquire(&self.dg.join(format!("{name}.lock")), REF_LOCK_TIMEOUT, true)
            .with_context(|| format!("cannot lock ref '{name}'"))?;
        if new.is_some() && matches!(self.entry(name)?, Entry::Dir) && fs::remove_dir(&path).is_err() {
            bail!("cannot lock ref '{name}': there is a non-empty directory '{}'", path.display());
        }
        let loose = match self.entry(name)? {
            Entry::File => self.read_loose(name)?,
            Entry::Missing => None,
            _ => bail!("cannot lock ref '{name}': {} is not a regular file", path.display()),
        };
        // A deletion holds packed-refs.lock until the loose ref is gone, as Git does, so a
        // concurrent `git pack-refs` cannot copy the old value back into packed-refs.
        let packed_lock = match new {
            None => Some(LockFile::acquire(&self.dg.join("packed-refs.lock"), PACKED_LOCK_TIMEOUT, false).context("cannot lock packed-refs")?),
            Some(_) => None,
        };
        let packed = self.read_packed()?;
        let current = match &loose {
            Some(Loose::Oid(oid)) => Some(oid.clone()),
            Some(Loose::Symbolic(_)) => bail!("cannot lock ref '{name}': symbolic ref"),
            Some(Loose::Broken) => bail!("cannot lock ref '{name}': unable to resolve reference"),
            None => packed.get(name).cloned(),
        };
        let current_oid = current.as_deref().and_then(parse_oid).unwrap_or(GitOid::ZERO);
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
                lock.write_all(format!("{new}\n").as_bytes())?;
                self.append_reflog(name, old, new)?;
                lock.commit(&path)
            }
            None => {
                if packed.contains_key(name) { self.rewrite_packed_without(name)?; }
                if loose.is_some() { remove_if_present(&path)?; }
                remove_if_present(&self.dg.join(&log_rel))?;
                remove_empty_parents(&self.dg.join("logs"), name);
                drop(packed_lock);
                drop(lock);
                remove_empty_parents(self.dg, name);
                Ok(())
            }
        }
    }

    /// Resolve `rel` component by component with exact names, rejecting symlinks at every level.
    fn entry(&self, rel: &str) -> Result<Entry> {
        let mut dir = self.dg.to_path_buf();
        let parts: Vec<&str> = rel.split('/').collect();
        for (i, part) in parts.iter().enumerate() {
            let path = dir.join(part);
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Entry::Missing),
                Err(e) if e.kind() == ErrorKind::NotADirectory => return Ok(Entry::UnderFile),
                Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
            };
            let exact = match fs::read_dir(&dir) {
                Ok(rd) => rd.filter_map(|e| e.ok()).any(|e| e.file_name() == *part),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Entry::Missing),
                Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
            };
            if !exact { return Ok(Entry::Folded(path)); }
            if meta.file_type().is_symlink() { bail!("refusing symlinked Git path {}", path.display()); }
            let last = i + 1 == parts.len();
            if meta.is_file() { return Ok(if last { Entry::File } else { Entry::UnderFile }); }
            if !meta.is_dir() { bail!("unexpected file type at {}", path.display()); }
            if last { return Ok(Entry::Dir); }
            dir = path;
        }
        Ok(Entry::Dir)
    }

    /// A loose ref under its exact name; a differently spelled or vanished file counts as absent.
    fn read_loose(&self, name: &str) -> Result<Option<Loose>> {
        if !matches!(self.entry(name)?, Entry::File) { return Ok(None); }
        match fs::read(self.dg.join(name)) {
            Ok(raw) => Ok(Some(parse_loose(&raw))),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read ref {name}")),
        }
    }

    /// Walk an exactly-named root with `read_dir`, so every collected name is spelled as on disk.
    fn collect_loose(&self, rel: &str, out: &mut BTreeMap<String, Loose>) -> Result<()> {
        let path = self.dg.join(rel);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        if meta.is_file() {
            if validate_strict_git_ref_name(rel).is_ok() {
                match fs::read(&path) {
                    Ok(raw) => { out.insert(rel.to_owned(), parse_loose(&raw)); }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e).with_context(|| format!("cannot read ref {rel}")),
                }
            }
            return Ok(());
        }
        if !meta.is_dir() { return Ok(()); }
        let rd = match fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        for entry in rd {
            let Some(file) = entry?.file_name().to_str().map(str::to_owned) else { continue };
            if file.ends_with(".lock") { continue; }
            self.collect_loose(&format!("{rel}/{file}"), out)?;
        }
        Ok(())
    }

    fn read_packed(&self) -> Result<BTreeMap<String, String>> {
        let path = self.dg.join("packed-refs");
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let raw = std::str::from_utf8(&raw).with_context(|| format!("corrupt {}", path.display()))?;
        let mut out = BTreeMap::new();
        for line in raw.lines() {
            if line.starts_with('#') || line.starts_with('^') || line.is_empty() { continue; }
            let parsed = line.split_once(' ').and_then(|(oid, name)| Some((parse_oid(oid)?, name)));
            let Some((oid, name)) = parsed else { bail!("corrupt {}: {line}", path.display()) };
            out.insert(name.to_owned(), oid.to_hex());
        }
        Ok(out)
    }

    /// Replace `packed-refs` without `name` (and its peeled `^` line). The caller holds
    /// `packed-refs.lock`; like Git, the new file is renamed into place while the lock stays held.
    fn rewrite_packed_without(&self, name: &str) -> Result<()> {
        let path = self.dg.join("packed-refs");
        let raw = String::from_utf8(fs::read(&path).with_context(|| format!("cannot read {}", path.display()))?)
            .with_context(|| format!("corrupt {}", path.display()))?;
        let mut body = String::with_capacity(raw.len());
        let mut skipping = false;
        for line in raw.lines() {
            if line.starts_with('^') && skipping { continue; }
            skipping = !line.starts_with('#') && line.split_once(' ').is_some_and(|(_, n)| n == name);
            if !skipping { body.push_str(line); body.push('\n'); }
        }
        let tmp = self.dg.join("packed-refs.new");
        let mut file = fs::File::create(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
        file.write_all(body.as_bytes())?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp, &path).with_context(|| format!("cannot replace {}", path.display()))
    }

    fn append_reflog(&self, name: &str, old: GitOid, new: GitOid) -> Result<()> {
        let log = self.dg.join("logs").join(name);
        let exists = match fs::symlink_metadata(&log) {
            Ok(m) if m.is_file() => true,
            Ok(_) => bail!("invalid Git reflog {}", log.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", log.display())),
        };
        let wanted = exists || match self.log_mode {
            LogMode::Always => true,
            LogMode::Branches => ["refs/heads/", "refs/remotes/", "refs/notes/"].iter().any(|p| name.starts_with(p)),
            LogMode::Never => false,
        };
        if !wanted { return Ok(()); }
        let Some(ident) = committer_ident(self.dg) else { return Ok(()) };
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        if let Some(parent) = log.parent() { fs::create_dir_all(parent)?; }
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&log).with_context(|| format!("cannot open {}", log.display()))?;
        f.write_all(format!("{old} {new} {ident} {secs} {}\n", tz_offset(secs)).as_bytes())?;
        Ok(())
    }
}

/// Git's loose ref syntax: `ref: <target>` or an object id, trailing whitespace ignored.
fn parse_loose(raw: &[u8]) -> Loose {
    let Ok(text) = std::str::from_utf8(raw) else { return Loose::Broken };
    let text = text.trim_end();
    if let Some(target) = text.strip_prefix("ref:") { return Loose::Symbolic(target.trim_start().to_owned()); }
    parse_oid(text).map_or(Loose::Broken, |oid| Loose::Oid(oid.to_hex()))
}

fn parse_oid(s: &str) -> Option<GitOid> {
    (s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| GitOid::from_hex(s).ok()).flatten()
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("cannot delete {}", path.display())),
        _ => Ok(()),
    }
}

fn is_dir_prefix(parent: &str, child: &str) -> bool {
    child.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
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

fn config_bool(v: &str) -> Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" | "" => Ok(false),
        other => bail!("invalid boolean config value '{other}'"),
    }
}

/// Parse Git config syntax into `(section, key, value)`, lower-casing names. A section with a
/// subsection is reported as `section "sub"`. Syntax this parser does not handle (line
/// continuations, malformed headers) is an error, never a guess.
fn parse_config(raw: &[u8]) -> Result<Vec<(String, String, String)>> {
    let text = String::from_utf8_lossy(raw);
    let mut section: Option<String> = None;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        if let Some(head) = rest.strip_prefix('[') {
            let name_end = head.find(|c: char| c == ']' || c.is_whitespace()).ok_or_else(|| anyhow!("bad section header: {line}"))?;
            let name = head[..name_end].to_ascii_lowercase();
            let tail = head[name_end..].trim_start();
            let (label, after) = match tail.strip_prefix('"') {
                Some(q) => {
                    let (sub, after) = parse_quoted(q).ok_or_else(|| anyhow!("bad section header: {line}"))?;
                    (format!("{name} \"{sub}\""), after.strip_prefix(']').ok_or_else(|| anyhow!("bad section header: {line}"))?)
                }
                None => (name, tail.strip_prefix(']').ok_or_else(|| anyhow!("bad section header: {line}"))?),
            };
            section = Some(label);
            rest = after.trim_start();
        }
        if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') { continue; }
        let key_end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).unwrap_or(rest.len());
        let key = rest[..key_end].to_ascii_lowercase();
        let after = rest[key_end..].trim_start();
        let value = if after.is_empty() || after.starts_with('#') || after.starts_with(';') {
            "true".to_owned()
        } else if let Some(v) = after.strip_prefix('=') {
            parse_value(v)?
        } else {
            bail!("bad config line: {line}");
        };
        let Some(section) = section.clone().filter(|_| !key.is_empty()) else { bail!("bad config line: {line}") };
        out.push((section, key, value));
    }
    Ok(out)
}

/// A quoted subsection name up to its closing quote, and the text after it.
fn parse_quoted(s: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &s[i + 1..])),
            '\\' => out.push(chars.next()?.1),
            c => out.push(c),
        }
    }
    None
}

/// A config value: quotes, escapes and unquoted comments as Git reads them.
fn parse_value(v: &str) -> Result<String> {
    let (mut out, mut pending, mut quoted) = (String::new(), String::new(), false);
    let mut chars = v.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => { out.push_str(&pending); pending.clear(); quoted = !quoted; }
            '\\' => {
                out.push_str(&pending);
                pending.clear();
                out.push(match chars.next() {
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('b') => '\u{8}',
                    Some(c @ ('\\' | '"')) => c,
                    _ => bail!("unsupported config escape or line continuation"),
                });
            }
            '#' | ';' if !quoted => break,
            c if c.is_whitespace() && !quoted => pending.push(c),
            c => { out.push_str(&pending); pending.clear(); out.push(c); }
        }
    }
    if quoted { bail!("unterminated quoted config value"); }
    Ok(out)
}

/// `Name <email>` from `git var GIT_COMMITTER_IDENT`: the one Git process this module may
/// start, once per process and only when a reflog entry is written. The time zone is computed
/// per entry. Without an identity Git would still log, so Layr warns and skips.
fn committer_ident(dg: &Path) -> Option<&'static str> {
    static IDENT: OnceLock<Option<String>> = OnceLock::new();
    IDENT.get_or_init(|| {
        let out = crate::git::clean_git_cmd().arg("--git-dir").arg(dg).args(["var", "GIT_COMMITTER_IDENT"]).output().ok();
        let parsed = out.filter(|o| o.status.success()).and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            let (rest, _tz) = s.rsplit_once(' ')?;
            Some(rest.rsplit_once(' ')?.0.to_owned())
        });
        if parsed.is_none() { eprintln!("warning: no Git committer identity; Layr mirror ref updates are not written to reflogs"); }
        parsed
    }).as_deref()
}

#[cfg(unix)]
fn tz_offset(secs: i64) -> String {
    // SAFETY: localtime_r writes only into the provided, zero-initialized `tm`.
    let off = unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() { 0 } else { tm.tm_gmtoff }
    };
    format!("{}{:02}{:02}", if off < 0 { '-' } else { '+' }, off.abs() / 3600, off.abs() % 3600 / 60)
}

#[cfg(not(unix))]
fn tz_offset(_secs: i64) -> String { "+0000".to_owned() }

/// A Git lock file: created exclusively, synced and closed before it is renamed into place,
/// removed on drop unless committed, and removed on SIGINT or SIGTERM while held.
struct LockFile { path: PathBuf, file: Option<fs::File>, slot: Option<usize>, committed: bool }

impl LockFile {
    fn acquire(path: &Path, timeout: Duration, create_parent: bool) -> Result<Self> {
        let start = Instant::now();
        let mut wait = Duration::from_millis(1);
        loop {
            if create_parent && let Some(parent) = path.parent() {
                fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
            }
            match fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(file) => return Ok(Self { path: path.to_path_buf(), file: Some(file), slot: signal_cleanup::register(path), committed: false }),
                // A concurrent prune of empty ref directories can remove the parent we just made.
                Err(e) if e.kind() == ErrorKind::NotFound && create_parent && start.elapsed() < timeout => {}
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

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        Ok(self.file.as_mut().context("lock already closed")?.write_all(bytes)?)
    }

    fn commit(mut self, target: &Path) -> Result<()> {
        let file = self.file.take().context("lock already closed")?;
        file.sync_data()?;
        drop(file);
        fs::rename(&self.path, target).with_context(|| format!("cannot rename {} into place", self.path.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        self.file = None;
        if !self.committed { let _ = fs::remove_file(&self.path); }
        signal_cleanup::unregister(self.slot.take());
    }
}

/// Paths of held locks, unlinked by a chained SIGINT/SIGTERM handler, as Git's own lock files
/// are, so Ctrl-C during a fan-out never leaves a stale lock in a mirror.
#[cfg(unix)]
mod signal_cleanup {
    use std::ffi::CString;
    use std::path::Path;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::Once;

    static SLOTS: [AtomicPtr<libc::c_char>; 8] = [const { AtomicPtr::new(std::ptr::null_mut()) }; 8];
    static mut PREVIOUS: [libc::sigaction; 2] = unsafe { std::mem::zeroed() };
    static INSTALL: Once = Once::new();
    const SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];

    pub(super) fn register(path: &Path) -> Option<usize> {
        use std::os::unix::ffi::OsStrExt;
        INSTALL.call_once(install);
        let raw = CString::new(path.as_os_str().as_bytes()).ok()?.into_raw();
        for (i, slot) in SLOTS.iter().enumerate() {
            if slot.compare_exchange(std::ptr::null_mut(), raw, Ordering::SeqCst, Ordering::SeqCst).is_ok() { return Some(i); }
        }
        // SAFETY: `raw` came from `into_raw` above and was not stored.
        drop(unsafe { CString::from_raw(raw) });
        None
    }

    pub(super) fn unregister(slot: Option<usize>) {
        let Some(i) = slot else { return };
        let raw = SLOTS[i].swap(std::ptr::null_mut(), Ordering::SeqCst);
        // SAFETY: every non-null slot holds a pointer from `CString::into_raw`.
        if !raw.is_null() { drop(unsafe { CString::from_raw(raw) }); }
    }

    /// An ignored signal stays ignored: the process keeps running and still needs its locks.
    fn install() {
        for (i, sig) in SIGNALS.iter().enumerate() {
            // SAFETY: plain sigaction calls; PREVIOUS is written once here, before the handler can run.
            unsafe {
                let prev = std::ptr::addr_of_mut!(PREVIOUS[i]);
                if libc::sigaction(*sig, std::ptr::null(), prev) != 0 || (*prev).sa_sigaction == libc::SIG_IGN { continue; }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as *const () as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(*sig, &action, prev);
            }
        }
    }

    extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        for slot in &SLOTS {
            let raw = slot.load(Ordering::SeqCst);
            // SAFETY: unlink is async-signal-safe; the pointer stays valid until unregister frees it.
            if !raw.is_null() { unsafe { libc::unlink(raw); } }
        }
        let i = usize::from(sig == libc::SIGTERM);
        // SAFETY: PREVIOUS was fully written by `install` before this handler was installed.
        unsafe {
            let prev = std::ptr::addr_of!(PREVIOUS[i]).read();
            if prev.sa_sigaction == libc::SIG_DFL {
                // Restore the default action; the re-raised signal is delivered when this handler returns.
                libc::sigaction(sig, &prev, std::ptr::null_mut());
                libc::raise(sig);
            } else if prev.sa_sigaction == libc::SIG_IGN {
            } else if prev.sa_flags & libc::SA_SIGINFO != 0 {
                let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = std::mem::transmute(prev.sa_sigaction);
                f(sig, info, ctx);
            } else {
                let f: extern "C" fn(libc::c_int) = std::mem::transmute(prev.sa_sigaction);
                f(sig);
            }
        }
    }
}

#[cfg(not(unix))]
mod signal_cleanup {
    pub(super) fn register(_: &std::path::Path) -> Option<usize> { None }
    pub(super) fn unregister(_: Option<usize>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo { _tmp: Tmp, dg: PathBuf, a: GitOid, b: GitOid }
    struct Tmp(PathBuf);
    impl Drop for Tmp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn git(dg: &Path, args: &[&str]) -> String {
        let out = crate::git::clean_git_cmd().arg("--git-dir").arg(dg).args(args)
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@e").env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@e")
            .output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn repo(bare: bool) -> Repo {
        let tmp = Tmp(std::env::temp_dir().join(format!("layr-git-refs-{}", uuid::Uuid::now_v7())));
        let dir = tmp.0.join("r");
        let mut init = Command::new("git");
        init.args(["init", "-q"]).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
        if bare { init.arg("--bare"); }
        assert!(init.arg(&dir).status().unwrap().success());
        let dg = if bare { dir } else { dir.join(".git") };
        let tree = git(&dg, &["mktree"]);
        let a = git(&dg, &["commit-tree", &tree, "-m", "a"]);
        let b = git(&dg, &["commit-tree", &tree, "-p", &a, "-m", "b"]);
        Repo { _tmp: tmp, dg, a: GitOid::from_hex(&a).unwrap(), b: GitOid::from_hex(&b).unwrap() }
    }

    fn for_each_ref(dg: &Path) -> BTreeMap<String, String> {
        git(dg, &["for-each-ref", "--format=%(refname) %(objectname)"]).lines()
            .filter_map(|l| l.split_once(' ')).map(|(n, o)| (n.to_owned(), o.to_owned())).collect()
    }

    fn assert_clean(dg: &Path) {
        git(dg, &["fsck", "--strict", "--no-progress"]);
        let mut stack = vec![dg.join("refs")];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap().flatten() {
                assert!(!e.file_name().to_string_lossy().ends_with(".lock"), "stale lock {}", e.path().display());
                if e.file_type().unwrap().is_dir() { stack.push(e.path()); }
            }
        }
        assert!(!dg.join("packed-refs.lock").exists());
    }

    fn case_insensitive_fs(dg: &Path) -> bool {
        fs::write(dg.join("CaseProbe"), "").unwrap();
        let folded = dg.join("caseprobe").exists();
        fs::remove_file(dg.join("CaseProbe")).unwrap();
        folded
    }

    /// Reads match `for-each-ref`; packed-only deletes keep other entries and peeled lines intact.
    #[test]
    fn reads_match_git_and_packed_only_deletes_keep_peeled_tags() {
        let r = repo(false);
        let (a, b) = (r.a.to_string(), r.b.to_string());
        git(&r.dg, &["update-ref", "refs/heads/packed", &a]);
        git(&r.dg, &["update-ref", "refs/heads/gone", &a]);
        git(&r.dg, &["tag", "-a", "keep", "-m", "keep", &a]);
        git(&r.dg, &["tag", "-a", "drop", "-m", "drop", &b]);
        git(&r.dg, &["pack-refs", "--all"]);
        git(&r.dg, &["update-ref", "refs/heads/loose/x", &b]);
        git(&r.dg, &["symbolic-ref", "refs/heads/sym", "refs/heads/packed"]);
        let mg = MirrorGit::open(&r.dg).unwrap();
        assert_eq!(mg.read_refs(&[]).unwrap(), for_each_ref(&r.dg));
        assert_eq!(mg.read_refs(&["refs/heads/loose"]).unwrap().len(), 1);
        assert_eq!(mg.read_refs(&["refs/heads/packed", "refs/tags/"]).unwrap().len(), 3);
        assert_eq!(mg.resolve_ref("refs/heads/sym").unwrap(), Some(a.clone()));
        assert!(fs::read_to_string(r.dg.join("packed-refs")).unwrap().contains("\n^"), "annotated tags are peeled");

        let drop_tag = git(&r.dg, &["rev-parse", "refs/tags/drop"]);
        mg.cas_update("refs/heads/gone", None, r.a).unwrap();
        mg.cas_update("refs/tags/drop", None, GitOid::from_hex(&drop_tag).unwrap()).unwrap();
        let packed = fs::read_to_string(r.dg.join("packed-refs")).unwrap();
        assert!(!packed.contains("refs/heads/gone") && !packed.contains("refs/tags/drop"));
        assert_eq!(packed.matches("\n^").count(), 1, "only the kept tag's peeled line remains: {packed}");
        let left: Vec<String> = for_each_ref(&r.dg).into_keys().collect();
        assert_eq!(left, ["refs/heads/loose/x", "refs/heads/packed", "refs/heads/sym", "refs/tags/keep"]);
        git(&r.dg, &["symbolic-ref", "--delete", "refs/heads/sym"]);
        assert_clean(&r.dg);
    }

    /// CAS, D/F conflicts, zero ids and symbolic refs are refused without leaving locks or dirs.
    #[test]
    fn refusals_leave_the_repository_untouched() {
        let r = repo(false);
        let (a, b) = (r.a.to_string(), r.b.to_string());
        git(&r.dg, &["update-ref", "refs/heads/packed", &a]);
        git(&r.dg, &["pack-refs", "--all"]);
        git(&r.dg, &["update-ref", "refs/heads/loose/x", &b]);
        git(&r.dg, &["symbolic-ref", "refs/heads/sym", "refs/heads/packed"]);
        let mg = MirrorGit::open(&r.dg).unwrap();
        assert!(mg.cas_update("refs/heads/packed", Some(r.b), r.b).is_err(), "stale old value");
        assert!(mg.cas_update("refs/heads/new", Some(r.b), r.a).is_err(), "absent ref with an old value");
        assert!(mg.cas_update("refs/heads/loose", Some(r.b), GitOid::ZERO).is_err(), "D/F with loose/x");
        assert!(mg.cas_update("refs/heads/packed/sub", Some(r.b), GitOid::ZERO).is_err(), "D/F with packed ref");
        assert!(mg.cas_update("refs/heads/new", Some(GitOid::ZERO), GitOid::ZERO).is_err(), "zero object id");
        assert!(mg.cas_update("refs/heads/sym", Some(r.b), r.a).is_err(), "symbolic ref update");
        assert!(mg.cas_update("refs/heads/sym", None, r.a).is_err(), "symbolic ref delete");
        assert_eq!(fs::read_to_string(r.dg.join("refs/heads/sym")).unwrap(), "ref: refs/heads/packed\n");
        assert!(!r.dg.join("refs/heads/packed").exists(), "no directory left from a refused lock");

        mg.cas_update("refs/heads/packed", Some(r.b), r.a).unwrap();
        mg.cas_update("refs/heads/new", Some(r.a), GitOid::ZERO).unwrap();
        assert_eq!(git(&r.dg, &["rev-parse", "refs/heads/packed"]), b);
        assert_eq!(git(&r.dg, &["rev-parse", "refs/heads/new"]), a);
        mg.cas_update("refs/heads/loose/x", None, r.b).unwrap();
        assert!(!r.dg.join("refs/heads/loose").exists() && r.dg.join("refs/heads").is_dir(), "emptied directory pruned");
        git(&r.dg, &["symbolic-ref", "--delete", "refs/heads/sym"]);
        assert_clean(&r.dg);
    }

    /// `refs/heads/foo` never reads, overwrites or deletes `refs/heads/Foo`, and symlinks under
    /// `refs/` are refused, on case-insensitive and case-sensitive filesystems alike.
    #[test]
    fn differently_spelled_and_symlinked_refs_fail_closed() {
        let r = repo(false);
        let a = r.a.to_string();
        git(&r.dg, &["update-ref", "refs/heads/Foo", &a]);
        git(&r.dg, &["update-ref", "refs/heads/Dir/x", &a]);
        git(&r.dg, &["symbolic-ref", "HEAD", "refs/heads/Foo"]);
        let mg = MirrorGit::open(&r.dg).unwrap();
        assert!(mg.read_refs(&["refs/heads/foo"]).unwrap().is_empty());
        assert!(mg.read_refs(&["refs/heads/dir"]).unwrap().is_empty());
        assert_eq!(mg.resolve_ref("refs/heads/foo").unwrap(), None);
        assert!(mg.cas_update("refs/heads/foo", None, r.a).is_err());
        assert!(mg.cas_update("refs/heads/foo", Some(r.b), r.a).is_err());
        assert!(mg.cas_update("refs/heads/dir/x", None, r.a).is_err());
        if case_insensitive_fs(&r.dg) {
            assert!(mg.cas_update("refs/heads/foo", Some(r.b), GitOid::ZERO).is_err(), "would clobber Foo");
            // A packed `foo` beside a loose `Foo`: deleting `foo` must not unlink `Foo`.
            fs::write(r.dg.join("packed-refs"), format!("# pack-refs with: peeled fully-peeled sorted \n{a} refs/heads/foo\n")).unwrap();
            assert!(mg.cas_update("refs/heads/foo", None, r.a).is_err());
            fs::remove_file(r.dg.join("packed-refs")).unwrap();
        }
        assert_eq!(git(&r.dg, &["rev-parse", "HEAD"]), a, "HEAD still resolves through refs/heads/Foo");
        assert_eq!(git(&r.dg, &["rev-parse", "refs/heads/Dir/x"]), a);

        #[cfg(unix)]
        {
            let outside = r.dg.parent().unwrap().join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("x"), format!("{a}\n")).unwrap();
            std::os::unix::fs::symlink(&outside, r.dg.join("refs/heads/link")).unwrap();
            assert!(mg.read_refs(&["refs/heads/link"]).is_err(), "symlinked scope root");
            assert!(!mg.read_refs(&[]).unwrap().contains_key("refs/heads/link/x"), "full walk skips symlinks");
            assert!(mg.cas_update("refs/heads/link/x", None, r.a).is_err());
            assert!(mg.cas_update("refs/heads/link/y", Some(r.a), GitOid::ZERO).is_err());
            assert!(outside.join("x").exists() && !outside.join("y").exists());
            fs::remove_file(r.dg.join("refs/heads/link")).unwrap();
        }
        assert_clean(&r.dg);
    }

    /// `HEAD` that Git rejects fails closed; valid symbolic and detached forms are read.
    #[test]
    fn head_target_rejects_what_git_rejects() {
        let r = repo(false);
        let mg = MirrorGit::open(&r.dg).unwrap();
        for bad in ["ref: \n", "ref: foo\n", " ref: refs/heads/main\n", "ref: refs/heads/.x\n", "garbage\n", ""] {
            fs::write(r.dg.join("HEAD"), bad).unwrap();
            assert!(mg.head_target().is_err(), "accepted HEAD {bad:?}");
        }
        fs::write(r.dg.join("HEAD"), "ref:refs/heads/x\r\n").unwrap();
        assert_eq!(mg.head_target().unwrap().as_deref(), Some("refs/heads/x"));
        fs::write(r.dg.join("HEAD"), format!("{}\n", r.a.to_string().to_uppercase())).unwrap();
        assert_eq!(mg.head_target().unwrap(), None);
    }

    /// Repository formats and config syntax this module does not fully understand fail closed.
    #[test]
    fn unknown_repository_formats_fail_closed() {
        let r = repo(false);
        let cfg = r.dg.join("config");
        let base = "[core]\n\trepositoryformatversion = 1\n\tbare = false\n";
        let open = |body: &str| { fs::write(&cfg, body).unwrap(); MirrorGit::open(&r.dg).map(|_| ()) };
        assert!(open(&format!("{base}[extensions] # comment\n\trefStorage = reftable\n")).is_err());
        assert!(open(&format!("{base}[extensions] refStorage = reftable\n")).is_err(), "inline key");
        assert!(open(&format!("{base}[extensions]\n\tobjectFormat = sha256\n")).is_err());
        assert!(open(&format!("{base}[extensions]\n\tsomethingNew = true\n")).is_err());
        assert!(open("[core]\n\trepositoryformatversion = 2\n").is_err());
        assert!(open(&format!("{base}[include]\n\tpath = other\n")).is_err());
        assert!(open(&format!("{base}[includeIf \"gitdir:/x\"]\n\tpath = other\n")).is_err());
        assert!(open(&format!("{base}[user]\n\tname = a \\\n b\n")).is_err(), "line continuation");
        assert!(open(&format!("{base}[extensions]\n\trefStorage = files # ok\n\tobjectFormat = \"sha1\"\n\tworktreeConfig\n")).is_ok());
        assert!(open(&format!("{base}[remote \"o]rigin\"]\n\turl = x ; y\n")).is_ok());
        fs::write(&cfg, base).unwrap();
        fs::write(r.dg.join("commondir"), "..\n").unwrap();
        assert!(MirrorGit::open(&r.dg).is_err(), "linked worktree Git directory");
        fs::remove_file(r.dg.join("commondir")).unwrap();
        fs::remove_file(&cfg).unwrap();
        assert!(MirrorGit::open(&r.dg).is_err(), "missing config");
    }

    /// Reflogs follow Git: branches are logged in non-bare repositories only, existing logs are
    /// appended to, and a deleted ref loses its log.
    #[test]
    fn reflogs_follow_core_bare_and_log_all_ref_updates() {
        let bare = repo(true);
        MirrorGit::open(&bare.dg).unwrap().cas_update("refs/heads/x", Some(bare.a), GitOid::ZERO).unwrap();
        assert!(!bare.dg.join("logs/refs/heads/x").exists());

        let r = repo(false);
        let mg = MirrorGit::open(&r.dg).unwrap();
        mg.cas_update("refs/heads/x", Some(r.a), GitOid::ZERO).unwrap();
        mg.cas_update("refs/heads/x", Some(r.b), r.a).unwrap();
        mg.cas_update("refs/tags/t", Some(r.a), GitOid::ZERO).unwrap();
        assert_eq!(git(&r.dg, &["reflog", "show", "--format=%H", "refs/heads/x"]).lines().count(), 2);
        assert!(!r.dg.join("logs/refs/tags/t").exists());
        mg.cas_update("refs/heads/x", None, r.b).unwrap();
        assert!(!r.dg.join("logs/refs/heads/x").exists());
        assert_clean(&r.dg);
    }

    /// Child half of `sigterm_removes_held_locks`: hold a lock, then die by SIGTERM.
    #[test]
    #[cfg(unix)]
    fn sigterm_child_holds_lock() {
        let Some(path) = std::env::var_os("LAYR_GIT_REFS_SIGNAL_LOCK") else { return };
        let ignored = std::env::var_os("LAYR_GIT_REFS_SIGNAL_IGNORED").is_some();
        // SAFETY: setting a disposition and raising a signal at the current process.
        if ignored { unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN); } }
        let _lock = LockFile::acquire(Path::new(&path), REF_LOCK_TIMEOUT, false).unwrap();
        unsafe { libc::raise(libc::SIGTERM); }
        assert!(ignored, "SIGTERM must terminate the child");
        assert!(Path::new(&path).exists(), "an ignored signal must keep the lock");
    }

    /// A process killed by SIGTERM while holding a ref lock removes the lock and still dies; with
    /// SIGTERM ignored, the process keeps running and keeps its lock.
    #[test]
    #[cfg(unix)]
    fn sigterm_removes_held_locks() {
        use std::os::unix::process::ExitStatusExt;
        let r = repo(false);
        let lock = r.dg.join("refs/heads/held.lock");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "git_refs::tests::sigterm_child_holds_lock", "--test-threads=1"])
            .env("LAYR_GIT_REFS_SIGNAL_LOCK", &lock).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .status().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "child must die by SIGTERM: {status:?}");
        assert!(!lock.exists(), "held lock must be removed on SIGTERM");
        let ignored = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "git_refs::tests::sigterm_child_holds_lock", "--test-threads=1"])
            .env("LAYR_GIT_REFS_SIGNAL_LOCK", &lock).env("LAYR_GIT_REFS_SIGNAL_IGNORED", "1")
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(ignored.success(), "an ignored SIGTERM keeps the process and its lock: {ignored:?}");
    }

    /// Deletions racing `git pack-refs --all --prune` never leave a deleted ref behind in packed-refs.
    #[test]
    fn deletes_racing_pack_refs_stay_deleted() {
        let r = repo(false);
        let names: Vec<String> = (0..40).map(|i| format!("refs/heads/race{i}")).collect();
        for n in &names { git(&r.dg, &["update-ref", n, &r.a.to_string()]); }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let packer = {
            let (dg, stop) = (r.dg.clone(), stop.clone());
            std::thread::spawn(move || while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = crate::git::clean_git_cmd().arg("--git-dir").arg(&dg).args(["pack-refs", "--all", "--prune"]).output();
            })
        };
        let mg = MirrorGit::open(&r.dg).unwrap();
        let deleted: Vec<&String> = names.iter().filter(|n| mg.cas_update(n, None, r.a).is_ok()).collect();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        packer.join().unwrap();
        assert!(deleted.len() > names.len() / 2, "most deletes succeed under contention: {}", deleted.len());
        let left = for_each_ref(&r.dg);
        for n in deleted { assert!(!left.contains_key(n.as_str()), "{n} resurrected"); }
        assert_clean(&r.dg);
    }
}
