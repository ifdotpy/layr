//! SQLite `action_cache` table helpers, atomic output writers, binary magic detection,
//! subprocess passthrough, response files and dep-file parsing for `layr-cc`
//! (`action_cache.rs`) and the build-graph adapters.

use anyhow::{Context, Result};
use layr_core::{ProjectDb, now_unix};
use layr_objects::ObjectId;
use rusqlite::params;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Shared symlink hop bound across verification and floor tracing (inherited from floor walker).
pub(crate) const MAX_SYMLINK_HOPS: usize = 32;
pub(crate) const MAX_DIR_WALK_DEPTH: usize = 32;
pub(crate) const MAX_DIR_WALK_BUDGET: usize = 20_000;
const MAX_RESPONSE_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) fn norm_slashes(s: &str) -> Cow<'_, str> {
    if cfg!(windows) && s.contains('\\') { s.replace('\\', "/").into() } else { s.into() }
}

pub(crate) fn norm_os_path(p: &Path) -> String {
    norm_slashes(&p.to_string_lossy()).into_owned()
}

pub(crate) fn is_not_found_or_not_dir(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

/// Open an existing lock file without creating it or following a link. `Ok(None)`: there is none.
/// `InvalidInput`: something other than a regular file is there.
pub(crate) fn open_lock_file(path: &Path, write: bool) -> std::io::Result<Option<fs::File>> {
    let regular = |m: fs::Metadata| m.is_file().then_some(()).ok_or(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    let Some(meta) = layr_objects::fsutil::lstat_opt(path)? else { return Ok(None) };
    regular(meta)?;
    let file = layr_objects::fsutil::opt_io(layr_objects::fsutil::open_nofollow(path, write, false))?;
    if let Some(file) = &file {
        regular(file.metadata()?)?;
    }
    Ok(file)
}

/// Resolve `p` against canonical `base` without crossing any symlink.
/// Returns `Ok(None)` if a component does not exist, `Err(())` on any symlink or I/O error.
pub(crate) fn resolve_no_symlink(base: &Path, p: &str) -> std::result::Result<Option<PathBuf>, ()> {
    let check = |cur: &Path| match fs::symlink_metadata(cur) {
        Ok(m) if !m.is_symlink() => Ok(true),
        Err(e) if is_not_found_or_not_dir(&e) => Ok(false),
        _ => Err(()),
    };
    let mut cur = if Path::new(p).is_absolute() { PathBuf::new() } else { base.to_path_buf() };
    for c in Path::new(p).components() {
        match c {
            Component::Prefix(pr) => cur.push(pr.as_os_str()),
            Component::RootDir => cur.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !cur.as_os_str().is_empty() && !check(&cur)? {
                    return Ok(None);
                }
                cur.pop();
            }
            Component::Normal(s) => {
                cur.push(s);
                if !check(&cur)? {
                    return Ok(None);
                }
            }
        }
    }
    match fs::canonicalize(&cur) {
        Ok(c) => Ok(Some(c)),
        Err(e) if is_not_found_or_not_dir(&e) => Ok(None),
        Err(_) => Err(()),
    }
}

pub(crate) fn resolve_under(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Find the first unescaped rule colon in a Makefile `.d` line (skipping Windows `C:\...` drive colons).
pub(crate) fn find_makefile_rule_colon(line: &str) -> Option<usize> {
    let (bytes, mut i) = (line.as_bytes(), 0usize);
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            if i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'/' | b'\\')) {
                i += 1;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_ninja_sep_char(c: char) -> bool {
    c.is_ascii_control() || c == ' ' || matches!(c, '#' | '$' | '*' | ';' | '<' | '>' | '^' | '`' | '|')
}

fn is_ninja_sep_at(rem: &str) -> bool {
    rem.is_empty() || (!rem.starts_with("$$") && rem.chars().next().is_some_and(is_ninja_sep_char))
}

/// Find the rule colon in a Ninja depfile line (`:` followed by EOF or a Ninja separator).
pub(crate) fn find_ninja_rule_colon(line: &str) -> Option<usize> {
    line.char_indices().find(|&(i, c)| c == ':' && is_ninja_sep_at(&line[i + 1..])).map(|(i, _)| i)
}

/// Tokenize the prerequisite list after `:` in a Makefile `.d` rule.
/// When `ninja` is true, matches Ninja's `DepfileParser` escapes and separators.
pub(crate) fn tokenize_makefile_prereqs(rest: &str, ninja: bool, mut on_tok: impl FnMut(String)) {
    let (mut cur, mut iter) = (String::new(), rest.chars());
    let mut flush = |cur: &mut String| {
        if ninja && cur.ends_with(':') {
            cur.pop();
        }
        if !cur.is_empty() {
            on_tok(std::mem::take(cur));
        }
    };
    while let Some(ch) = iter.next() {
        if ch == '\\' {
            if ninja {
                let mut n = 1usize;
                while iter.as_str().starts_with('\\') {
                    iter.next();
                    n += 1;
                }
                match iter.as_str().chars().next() {
                    Some(' ') if n % 2 == 1 => {
                        cur.extend(std::iter::repeat_n('\\', n / 2));
                        cur.push(iter.next().unwrap());
                    }
                    Some(' ') => cur.extend(std::iter::repeat_n('\\', n)),
                    Some('#') => {
                        cur.extend(std::iter::repeat_n('\\', n - 1));
                        cur.push('#');
                        iter.next();
                    }
                    Some(':') => {
                        iter.next();
                        if iter.as_str().is_empty() || iter.as_str().starts_with([' ', '\t', '\r', '\n']) {
                            cur.extend(std::iter::repeat_n('\\', n));
                        } else {
                            cur.extend(std::iter::repeat_n('\\', n - 1));
                            cur.push(':');
                        }
                    }
                    Some('\r') if n == 1 => {
                        iter.next();
                        flush(&mut cur);
                    }
                    Some(c) if !matches!(c, '\r' | '\n') => {
                        cur.extend(std::iter::repeat_n('\\', n));
                        cur.push(c);
                        iter.next();
                    }
                    _ => cur.extend(std::iter::repeat_n('\\', n)),
                }
                continue;
            }
            if iter.as_str().chars().next().is_some_and(|n| matches!(n, ' ' | '#' | '\\' | ':')) {
                cur.push(iter.next().unwrap());
                continue;
            }
            cur.push(ch);
        } else if ninja && ch == '$' && iter.as_str().starts_with('$') {
            cur.push(iter.next().unwrap());
        } else if (!ninja && ch.is_ascii_whitespace()) || (ninja && is_ninja_sep_char(ch)) {
            flush(&mut cur);
        } else {
            cur.push(ch);
        }
    }
    flush(&mut cur);
}

/// Iterate Makefile `.d` prerequisites across continuation-joined lines (stopping early when `f` returns `true`).
pub(crate) fn for_each_makefile_prereq(text: &str, ninja: bool, first_rule_only: bool, mut f: impl FnMut(&str) -> bool) {
    let mut cont = String::new();
    for raw_line in text.lines().chain(std::iter::once("")) {
        let trimmed = raw_line.trim_end_matches('\r');
        if let Some(stripped) = trimmed.strip_suffix('\\') {
            cont.push_str(stripped);
            cont.push(' ');
            continue;
        }
        let line = if cont.is_empty() {
            trimmed.to_owned()
        } else {
            cont.push_str(trimmed);
            std::mem::take(&mut cont)
        };
        if line.trim_start().starts_with('#') {
            continue;
        }
        let Some(colon) = find_makefile_rule_colon(&line) else { continue };
        let mut stop = false;
        tokenize_makefile_prereqs(&line[colon + 1..], ninja, |tok| {
            if !stop {
                stop = f(&tok);
            }
        });
        if stop || first_rule_only {
            break;
        }
    }
}

pub(crate) fn push_path_components(p: &Path, base: &mut PathBuf, queue: &mut VecDeque<OsString>, keep_root: bool) {
    for c in p.components() {
        match c {
            Component::Prefix(pr) if keep_root => base.push(pr.as_os_str()),
            Component::RootDir if keep_root => base.push(c.as_os_str()),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
        }
    }
}

pub(crate) fn is_abs_dep_bytes(b: &[u8]) -> bool {
    b.starts_with(b"/")
        || b.starts_with(b"\\\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
}

pub(crate) fn is_abs_dep_path(p: &str) -> bool {
    is_abs_dep_bytes(p.as_bytes())
}

pub(crate) fn is_unbumpable_or_ancestor<'a>(rel: &str, unbumpable: &'a [String]) -> Option<&'a str> {
    unbumpable
        .iter()
        .map(String::as_str)
        .find(|&u| u == rel || (rel.starts_with(u) && rel.as_bytes().get(u.len()) == Some(&b'/')))
}

fn has_delimited_seg(hay: &str, needle: &str) -> bool {
    let mut off = 0;
    while let Some(rel) = hay[off..].find('/') {
        let start = off + rel + 1;
        if hay[start..].strip_prefix(needle).is_some_and(|r| r.starts_with('/')) {
            return true;
        }
        off = start;
    }
    false
}

pub(crate) fn path_overlaps_unbumpable<'a>(norm: &str, unbumpable: &'a [String], suffix_mode: bool) -> Option<&'a str> {
    unbumpable.iter().map(String::as_str).find(|&u| {
        u == norm
            || u.strip_prefix(norm).is_some_and(|r| r.starts_with('/'))
            || norm.strip_prefix(u).is_some_and(|r| r.starts_with('/'))
            || (suffix_mode
                && (u.strip_suffix(norm).is_some_and(|l| l.ends_with('/'))
                    || norm.strip_suffix(u).is_some_and(|l| l.ends_with('/'))
                    || has_delimited_seg(u, norm)
                    || has_delimited_seg(norm, u)))
    })
}

/// Core bounded symlink-following path walker shared by `trace_symlink_queue` and Cargo's
/// `input_floor` path tracer. Returns `Break(v)` on early stop, `Continue(end)` on completion.
pub(crate) fn walk_symlink_queue<T>(
    mut cur: PathBuf,
    mut queue: VecDeque<OsString>,
    on_parent_escape: &dyn Fn(&Path) -> Option<T>,
    on_step: &mut dyn FnMut(&Path, bool, bool) -> ControlFlow<T>,
    on_missing: &dyn Fn(&Path, bool, std::io::ErrorKind) -> ControlFlow<T>,
    on_err: &dyn Fn() -> T,
) -> ControlFlow<T, PathBuf> {
    let mut hops = 0usize;
    on_step(&cur, queue.is_empty(), false)?;
    while let Some(seg) = queue.pop_front() {
        if seg == ".." {
            if let Some(v) = on_parent_escape(&cur) {
                return ControlFlow::Break(v);
            }
            cur.pop();
        } else {
            cur.push(&seg);
        }
        on_step(&cur, queue.is_empty(), false)?;
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                on_step(&cur, queue.is_empty(), true)?;
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return ControlFlow::Break(on_err());
                }
                let Ok(target) = fs::read_link(&cur) else {
                    return ControlFlow::Break(on_err());
                };
                let mut next_base =
                    if target.is_absolute() { PathBuf::new() } else { cur.parent().unwrap_or(Path::new("/")).to_path_buf() };
                let mut next_q = VecDeque::new();
                push_path_components(&target, &mut next_base, &mut next_q, true);
                next_q.append(&mut queue);
                cur = next_base;
                queue = next_q;
                on_step(&cur, queue.is_empty(), false)?;
            }
            Ok(_) => {}
            Err(e) if is_not_found_or_not_dir(&e) => on_missing(&cur, queue.is_empty(), e.kind())?,
            Err(_) => return ControlFlow::Break(on_err()),
        }
    }
    ControlFlow::Continue(cur)
}

/// Follow an on-disk path component-by-component (up to `MAX_SYMLINK_HOPS` symlink hops) checking
/// whether any traversed component or terminal target overlaps `unbumpable` under `canon_root`.
/// Optional callbacks allow callers to skip managed caches and inspect terminal directories.
pub(crate) fn trace_symlink_queue(
    base: &Path,
    queue: VecDeque<OsString>,
    canon_root: &Path,
    unbumpable: &[String],
    fail_on_escape: bool,
    is_ignored_dir: &dyn Fn(&Path) -> bool,
    on_terminal_dir: &mut dyn FnMut(&Path) -> Option<String>,
) -> Option<String> {
    let check_in_root = |p: &Path, at_end: bool| -> Option<String> {
        if at_end && !p.as_os_str().is_empty() && canon_root.starts_with(p) {
            return unbumpable.first().cloned();
        }
        let rel = p.strip_prefix(canon_root).ok()?;
        let s = norm_os_path(rel);
        if s.is_empty() {
            return at_end.then(|| unbumpable[0].clone());
        }
        if at_end {
            path_overlaps_unbumpable(&s, unbumpable, false).map(str::to_owned)
        } else {
            is_unbumpable_or_ancestor(&s, unbumpable).map(str::to_owned)
        }
    };
    let res = walk_symlink_queue(
        base.to_path_buf(),
        queue,
        &|p| (fail_on_escape && p == canon_root).then(|| unbumpable.first().cloned()),
        &mut |p, at_end, is_link| {
            if is_link {
                return ControlFlow::Continue(());
            }
            if let Some(hit) = check_in_root(p, at_end) {
                return ControlFlow::Break(Some(hit));
            }
            if at_end && is_ignored_dir(p) {
                return ControlFlow::Break(None);
            }
            ControlFlow::Continue(())
        },
        &|_, _, kind| {
            if kind == std::io::ErrorKind::NotFound {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(unbumpable.first().cloned())
            }
        },
        &|| unbumpable.first().cloned(),
    );
    match res {
        ControlFlow::Break(v) => v,
        ControlFlow::Continue(cur) if is_ignored_dir(&cur) => None,
        ControlFlow::Continue(cur) if fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir()) => on_terminal_dir(&cur),
        ControlFlow::Continue(_) => None,
    }
}

pub(crate) fn symlink_chain_hits(root: &Path, start: &str, unbumpable: &[String]) -> Option<String> {
    if unbumpable.is_empty() {
        return None;
    }
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut queue = VecDeque::new();
    push_path_components(Path::new(start), &mut PathBuf::new(), &mut queue, false);
    trace_symlink_queue(&canon_root, queue, &canon_root, unbumpable, true, &|_| false, &mut |_| None)
}

/// Normalize a dep-file path against the workspace root (and optional relative base dir) and
/// test whether it overlaps any repo-relative unbumpable changed path (exact, parent, child,
/// or traversed symlink).
pub(crate) fn dep_matches_unbumpable<'a>(
    raw: &str,
    root: &Path,
    root_prefix: &str,
    old_prefix: Option<&str>,
    base_rel: Option<&str>,
    unbumpable: &'a [String],
    allow_suffix: bool,
) -> Option<&'a str> {
    if unbumpable.is_empty() {
        return None;
    }
    let win = cfg!(windows)
        || old_prefix.is_some_and(|p| p.contains('\\'))
        || (raw.len() >= 3 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' && raw.as_bytes()[2] == b'\\');
    let norm_raw: Cow<'_, str> = if win { Cow::Owned(raw.replace('\\', "/")) } else { Cow::Borrowed(raw) };
    let root_p = root_prefix.trim_end_matches('/');
    let old_p = old_prefix.map(|o| o.trim_end_matches('/'));
    let s = norm_raw.trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    let first = || unbumpable.first().map(String::as_str);
    if s == root_p || old_p == Some(s) {
        return first();
    }
    let rel = s
        .strip_prefix(root_p)
        .and_then(|r| r.strip_prefix('/'))
        .or_else(|| old_p.and_then(|o| s.strip_prefix(o)).and_then(|r| r.strip_prefix('/')));
    if rel.is_none() && is_abs_dep_path(raw) {
        return None;
    }
    let joined = match (rel, base_rel) {
        (Some(r), _) => r.to_owned(),
        (None, Some(b)) if !b.is_empty() => format!("{b}/{s}"),
        (None, _) => s.to_owned(),
    };
    if let Some(hit) = symlink_chain_hits(root, &joined, unbumpable) {
        return unbumpable.iter().find(|u| **u == hit).map(String::as_str).or_else(first);
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut had_leading_parent = false;
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    had_leading_parent = true;
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return first();
    }
    path_overlaps_unbumpable(&parts.join("/"), unbumpable, allow_suffix || had_leading_parent)
}

pub(crate) fn lookup_action_oid(db: &ProjectDb, key: &str) -> Result<Option<ObjectId>> {
    Ok(db
        .query_opt("SELECT object_id FROM action_cache WHERE key = ?1", params![key], |r| r.get::<_, String>(0))?
        .and_then(|s| ObjectId::from_hex(&s).ok()))
}

pub(crate) fn upsert_action_row(db: &ProjectDb, key: &str, oid: &ObjectId, stored_len: i64) -> Result<()> {
    let now = now_unix();
    db.write(|tx| {
        tx.execute(
            "INSERT INTO action_cache(key, object_id, bytes, created_at, last_used_at)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(key) DO UPDATE SET
                object_id = excluded.object_id,
                bytes = excluded.bytes,
                last_used_at = excluded.last_used_at",
            params![key, oid.to_hex(), stored_len, now, now],
        )?;
        Ok(())
    })
}

/// Expand before option parsing (including values such as `-D @definitions`), only for
/// lookup. The compiler always receives the original argv and reopens the files on a miss.
/// Only whitespace-separated arguments are expanded: GCC and Clang agree on space, tab, CR
/// and LF, but not on VT, FF, quoting, escapes or nested response files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ResponseFiles(Vec<(PathBuf, String)>);

impl ResponseFiles {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn expand<'a>(args: &'a [String], cwd: &Path) -> Option<(Cow<'a, [String]>, Self)> {
        if !args.iter().any(|a| a.starts_with('@')) {
            return Some((Cow::Borrowed(args), Self::default()));
        }

        let mut files = Vec::new();
        let mut expanded = Vec::new();
        // Bound total input to the daemon, including repeated references to the same file.
        let mut remaining = MAX_RESPONSE_FILE_BYTES;
        for arg in args {
            let Some(name) = arg.strip_prefix('@') else {
                expanded.push(arg.clone());
                continue;
            };
            let path = cwd.join(name);
            if name == "-" || name.starts_with('@') || !path.is_file() {
                return None;
            }
            let mut text = String::new();
            fs::File::open(&path).ok()?.take(remaining + 1).read_to_string(&mut text).ok()?;
            remaining = remaining.checked_sub(text.len() as u64)?;
            if text.starts_with('\u{feff}') || text.contains(['\0', '"', '\'', '\\', '\x0b', '\x0c']) {
                return None;
            }
            for token in text.split_ascii_whitespace() {
                if token.starts_with('@') {
                    return None;
                }
                expanded.push(token.to_owned());
            }
            files.push((path, blake3::hash(text.as_bytes()).to_hex().to_string()));
        }
        Some((Cow::Owned(expanded), Self(files)))
    }

    /// Never store a build under the lookup key if its arguments changed during compilation.
    pub(crate) fn unchanged(&self) -> bool {
        self.0
            .iter()
            .all(|(path, digest)| path.is_file() && crate::digest_cache::hash_file_blake3(path).is_ok_and(|h| h == *digest))
    }
}

pub(crate) fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler).args(args).status().with_context(|| format!("exec compiler '{compiler}'"))?;
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn touch_action_keys(db: &ProjectDb, keys: &[&str]) {
    let now = now_unix();
    let _ = db.write(|tx| {
        let mut stmt = tx.prepare_cached("UPDATE action_cache SET last_used_at = ?1 WHERE key = ?2")?;
        for k in keys {
            stmt.execute(params![now, k])?;
        }
        Ok(())
    });
}

pub(crate) fn is_native_executable_binary(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    if fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_err() {
        return false;
    }
    matches!(
        &magic,
        b"\x7fELF"
            | b"\xfe\xed\xfa\xcf"
            | b"\xcf\xfa\xed\xfe"
            | b"\xfe\xed\xfa\xce"
            | b"\xce\xfa\xed\xfe"
            | b"\xca\xfe\xba\xbe"
            | b"\xbe\xba\xfe\xca"
    ) || &magic[..2] == b"MZ"
}

pub(crate) fn write_output_file_atomic(path: &Path, bytes: &[u8], tag: &str) -> Result<()> {
    layr_objects::fsutil::write_file_atomic(path, bytes, tag, None, false)
}

pub(crate) fn read_json_file<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T, tag: &str) {
    if let Ok(bytes) = serde_json::to_vec(value) {
        let _ = write_output_file_atomic(path, &bytes, tag);
    }
}

#[cfg(test)]
mod response_tests;
