//! SQLite `action_cache` table helpers, atomic output writers, binary magic detection,
//! subprocess passthrough, response files and dep-file parsing for `layr-cc`
//! (`action_cache.rs`) and the build-graph adapters.

use anyhow::{Context, Result};
use layr_core::{now_unix, ProjectDb};
use layr_objects::ObjectId;
use rusqlite::params;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COMMON_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn resolve_under(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

/// Find the first unescaped rule colon in a Makefile `.d` line (skipping Windows `C:\...` drive colons).
pub(crate) fn find_makefile_rule_colon(line: &str) -> Option<usize> {
    let (bytes, mut i) = (line.as_bytes(), 0usize);
    while i < bytes.len() {
        if bytes[i] == b'\\' { i += 2; continue; }
        if bytes[i] == b':' {
            if i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'/' | b'\\')) { i += 1; continue; }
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
        if ninja && cur.ends_with(':') { cur.pop(); }
        if !cur.is_empty() { on_tok(std::mem::take(cur)); }
    };
    while let Some(ch) = iter.next() {
        if ch == '\\' {
            if ninja {
                let mut n = 1usize;
                while iter.as_str().starts_with('\\') { iter.next(); n += 1; }
                match iter.as_str().chars().next() {
                    Some(' ') if n % 2 == 1 => { cur.extend(std::iter::repeat_n('\\', n / 2)); cur.push(iter.next().unwrap()); }
                    Some(' ') => cur.extend(std::iter::repeat_n('\\', n)),
                    Some('#') => { cur.extend(std::iter::repeat_n('\\', n - 1)); cur.push('#'); iter.next(); }
                    Some(':') => {
                        iter.next();
                        if iter.as_str().is_empty() || iter.as_str().starts_with([' ', '\t', '\r', '\n']) { cur.extend(std::iter::repeat_n('\\', n)); }
                        else { cur.extend(std::iter::repeat_n('\\', n - 1)); cur.push(':'); }
                    }
                    Some('\r') if n == 1 => { iter.next(); flush(&mut cur); }
                    Some(c) if !matches!(c, '\r' | '\n') => { cur.extend(std::iter::repeat_n('\\', n)); cur.push(c); iter.next(); }
                    _ => cur.extend(std::iter::repeat_n('\\', n)),
                }
                continue;
            }
            if iter.as_str().chars().next().is_some_and(|n| matches!(n, ' ' | '#' | '\\' | ':')) { cur.push(iter.next().unwrap()); continue; }
            cur.push(ch);
        } else if ninja && ch == '$' && iter.as_str().starts_with('$') { cur.push(iter.next().unwrap()); }
        else if (!ninja && ch.is_ascii_whitespace()) || (ninja && is_ninja_sep_char(ch)) { flush(&mut cur); }
        else { cur.push(ch); }
    }
    flush(&mut cur);
}

pub(crate) fn is_abs_dep_path(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with('/') || p.starts_with("\\\\") || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
}

pub(crate) fn is_unbumpable_or_ancestor<'a>(rel: &str, unbumpable: &'a [String]) -> Option<&'a str> {
    unbumpable.iter().map(String::as_str).find(|&u| u == rel || (rel.starts_with(u) && rel.as_bytes().get(u.len()) == Some(&b'/')))
}

pub(crate) fn path_overlaps_unbumpable<'a>(norm: &str, unbumpable: &'a [String], suffix_mode: bool) -> Option<&'a str> {
    unbumpable.iter().map(String::as_str).find(|&u| {
        u == norm || u.starts_with(&format!("{norm}/")) || norm.starts_with(&format!("{u}/"))
            || (suffix_mode
                && (u.ends_with(&format!("/{norm}")) || norm.ends_with(&format!("/{u}"))
                    || u.contains(&format!("/{norm}/")) || norm.contains(&format!("/{u}/"))))
    })
}

/// Follow an on-disk path component-by-component (up to 16 symlink hops) to detect if an
/// unchanged alias or `..` step traverses any path in `unbumpable`.
pub(crate) fn symlink_chain_hits<'a>(root: &Path, start: &str, unbumpable: &'a [String]) -> Option<&'a str> {
    let root_s = root.to_string_lossy();
    let root_p = root_s.trim_end_matches('/');
    let mut cur = start.to_owned();
    for _ in 0..16 {
        let mut built = Vec::new();
        let mut redirected = None;
        let segs: Vec<&str> = cur.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
        for (i, seg) in segs.iter().enumerate() {
            if *seg == ".." {
                if built.pop().is_none() { return unbumpable.first().map(String::as_str); }
                continue;
            }
            built.push(*seg);
            let rel = built.join("/");
            let hit = if i + 1 == segs.len() {
                path_overlaps_unbumpable(&rel, unbumpable, false)
            } else {
                is_unbumpable_or_ancestor(&rel, unbumpable)
            };
            if let Some(u) = hit { return Some(u); }
            let full = root.join(&rel);
            let Ok(meta) = full.symlink_metadata() else { continue };
            if meta.file_type().is_symlink() {
                let Ok(target) = fs::read_link(&full) else { return unbumpable.first().map(String::as_str); };
                let t = target.to_string_lossy();
                let mut next_parts: Vec<String> = if t.starts_with('/') {
                    let t_trim = t.trim_end_matches('/');
                    if t_trim == root_p {
                        Vec::new()
                    } else if let Some(r) = t_trim.strip_prefix(root_p).and_then(|r| r.strip_prefix('/')) {
                        vec![r.to_owned()]
                    } else {
                        return None;
                    }
                } else {
                    let mut p: Vec<String> = built[..built.len() - 1].iter().map(|s| (*s).to_owned()).collect();
                    p.push(t.into_owned());
                    p
                };
                if i + 1 < segs.len() { next_parts.push(segs[i + 1..].join("/")); }
                redirected = Some(next_parts.join("/"));
                break;
            }
        }
        match redirected {
            Some(next) => cur = next,
            None => return None,
        }
    }
    unbumpable.first().map(String::as_str)
}

/// Normalize a dep-file path against the workspace root (and optional relative base dir) and
/// test whether it overlaps any repo-relative unbumpable changed path (exact, parent, child,
/// or traversed symlink).
pub(crate) fn dep_matches_unbumpable<'a>(
    raw: &str, root: &Path, root_prefix: &str, old_prefix: Option<&str>, base_rel: Option<&str>,
    unbumpable: &'a [String], allow_suffix: bool,
) -> Option<&'a str> {
    let win = cfg!(windows)
        || old_prefix.is_some_and(|p| p.contains('\\'))
        || (raw.len() >= 3 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' && raw.as_bytes()[2] == b'\\');
    let norm_raw: Cow<'_, str> = if win { Cow::Owned(raw.replace('\\', "/")) } else { Cow::Borrowed(raw) };
    let root_p = root_prefix.trim_end_matches('/');
    let old_p = old_prefix.map(|o| o.trim_end_matches('/'));
    let s = norm_raw.trim_end_matches('/');
    if s.is_empty() { return None; }
    if s == root_p || old_p == Some(s) { return unbumpable.first().map(String::as_str); }
    let rel = s.strip_prefix(root_p).and_then(|r| r.strip_prefix('/'))
        .or_else(|| old_p.and_then(|o| s.strip_prefix(o)).and_then(|r| r.strip_prefix('/')));
    if rel.is_none() && is_abs_dep_path(raw) { return None; }
    let joined = match (rel, base_rel) {
        (Some(r), _) => r.to_owned(),
        (None, Some(b)) if !b.is_empty() => format!("{b}/{s}"),
        (None, _) => s.to_owned(),
    };
    if let Some(u) = symlink_chain_hits(root, &joined, unbumpable) { return Some(u); }
    let mut parts: Vec<&str> = Vec::new();
    let mut had_leading_parent = false;
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => if parts.pop().is_none() { had_leading_parent = true; },
            other => parts.push(other),
        }
    }
    if parts.is_empty() { return unbumpable.first().map(String::as_str); }
    let norm = parts.join("/");
    path_overlaps_unbumpable(&norm, unbumpable, allow_suffix || had_leading_parent)
}

pub(crate) fn lookup_action_oid(db: &ProjectDb, key: &str) -> Result<Option<ObjectId>> {
    Ok(db
        .query_opt(
            "SELECT object_id FROM action_cache WHERE key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )?
        .and_then(|s| ObjectId::from_hex(&s).ok()))
}

pub(crate) fn upsert_action_row(
    db: &ProjectDb,
    key: &str,
    oid: &ObjectId,
    stored_len: i64,
) -> Result<()> {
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
        let mut remaining = 4 * 1024 * 1024u64;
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
        self.0.iter().all(|(path, digest)| {
            path.is_file() && crate::digest_cache::hash_file_blake3(path).is_ok_and(|h| h == *digest)
        })
    }
}

pub(crate) fn run_passthrough(compiler: &str, args: &[String]) -> Result<i32> {
    let status = Command::new(compiler)
        .args(args)
        .status()
        .with_context(|| format!("exec compiler '{compiler}'"))?;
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
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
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
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = COMMON_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("out");
    let tmp = parent.join(format!(
        ".{file_name}.{tag}.{}.{}.tmp",
        std::process::id(),
        seq
    ));
    let mut file = fs::File::create_new(&tmp).with_context(|| format!("create temp {}", tmp.display()))?;
    let written = file.write_all(bytes);
    drop(file);
    if let Err(e) = written.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {} via {}", path.display(), tmp.display()));
    }
    Ok(())
}

pub(crate) fn read_json_file<T: DeserializeOwned + Default>(path: &Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn write_json_file<T: Serialize>(path: &Path, value: &T, tag: &str) {
    if let Ok(bytes) = serde_json::to_vec(value) {
        let _ = write_output_file_atomic(path, &bytes, tag);
    }
}

#[cfg(test)]
mod response_tests;
