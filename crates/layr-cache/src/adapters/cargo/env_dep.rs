//! Cargo compile-time `env-dep` detection and single-pass multi-prefix path relocation.

use Cow::*;
use DepRelocate::*;
use anyhow::Result;
use std::{
    borrow::Cow,
    fs,
    path::{Path, PathBuf},
};

use crate::{adapters::normalize_prefix, cache_common::for_each_makefile_prereq};

use super::{read_with_mtime, write_relocated};

fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    let (mut cur, mut tail) = (path, vec![]);
    while !cur.exists() {
        tail.push(cur.file_name()?);
        cur = cur.parent()?;
    }
    let mut resolved = fs::canonicalize(cur).ok()?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Some(resolved)
}

/// Build `(old, new)` relocation prefix pairs ordered longest-`old`-first, including the
/// canonicalized pair when `old_root` crosses a symlink prefix (e.g. macOS `/var -> /private/var`).
pub(super) fn relocation_pairs(old_root: Option<&Path>, new_root: &Path) -> Vec<(String, String)> {
    let new_prefix = normalize_prefix(new_root);
    let Some(old_path) = old_root else {
        return vec![];
    };
    let old_prefix = normalize_prefix(old_path);
    if old_prefix.is_empty() || old_prefix == new_prefix {
        return vec![];
    }
    let canon_old = canonicalize_existing_prefix(old_path).map(|p| normalize_prefix(&p));
    let canon_new = canonicalize_existing_prefix(new_root).map(|p| normalize_prefix(&p));
    if canon_old.is_some() && canon_old == canon_new {
        return vec![];
    }
    let mut pairs = vec![(old_prefix.clone(), new_prefix)];
    if let (Some(co), Some(cn)) = (canon_old, canon_new)
        && !co.is_empty()
        && co != old_prefix
        && co != cn
    {
        pairs.push((co, cn));
    }
    pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    pairs
}

/// Single-pass left-to-right replacement across `(old, new)` pairs in O(K*L) time.
pub(super) fn replace_pairs<'a>(text: &'a str, pairs: &[(String, String)]) -> Cow<'a, str> {
    if pairs.is_empty() {
        return Borrowed(text);
    }
    let mut next: Vec<Option<usize>> =
        pairs.iter().map(|(old, _)| (!old.is_empty()).then(|| text.find(old.as_str())).flatten()).collect();
    let (mut out, mut cursor) = (None::<String>, 0usize);
    loop {
        let mut best = None;
        for (slot, (old, new)) in next.iter_mut().zip(pairs) {
            if let Some(pos) = *slot
                && pos < cursor
            {
                *slot = text[cursor..].find(old.as_str()).map(|rel| cursor + rel);
            }
            if let Some(pos) = *slot
                && best.is_none_or(|(bp, blen, _)| pos < bp || (pos == bp && old.len() > blen))
            {
                best = Some((pos, old.len(), new.as_str()));
            }
        }
        let Some((pos, len, new)) = best else { break };
        let ends_sep = text.as_bytes()[pos + len - 1] == b'/' || text.as_bytes()[pos + len - 1] == b'\\';
        let next_b = text.as_bytes().get(pos + len).copied();
        let boundary = ends_sep
            || matches!(
                next_b,
                None | Some(
                    b'/' | b'\\' | b':' | b'"' | b'\'' | b',' | b';' | b' ' | b'\t' | b'\r' | b'\n' | b')' | b']' | b'}' | 0
                )
            );
        if !boundary {
            if let Some(buf) = &mut out {
                buf.push_str(&text[cursor..pos + 1]);
            }
            cursor = pos + 1;
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.push_str(&text[cursor..pos]);
        buf.push_str(new);
        cursor = pos + len;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&text[cursor..]);
            Owned(buf)
        }
        None => Borrowed(text),
    }
}

fn unescape_env_dep_val(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') {
        return Borrowed(raw);
    }
    let (mut out, mut chars) = (String::with_capacity(raw.len()), raw.chars());
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('0') => out.push('\0'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    Owned(out)
}

pub(super) fn norm_win_for_match(s: &str) -> String {
    let mut bytes = s.replace('\\', "/").replace("//?/UNC/", "//").replace("//?/", "").into_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].is_ascii_uppercase()
            && bytes[i + 1] == b':'
            && bytes[i + 2] == b'/'
            && (i == 0
                || matches!(
                    bytes[i - 1],
                    b':' | b';' | b'=' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b'(' | b'[' | b'{'
                ))
        {
            bytes[i] = bytes[i].to_ascii_lowercase();
        }
    }
    String::from_utf8(bytes).expect("ASCII drive-letter fold preserves UTF-8")
}

pub(super) fn env_val_references_root(val: &str, old: &str) -> bool {
    if old.is_empty() {
        return false;
    }
    let check = |hay: &str, needle: &str| -> bool {
        if needle.is_empty() {
            return false;
        }
        let is_before =
            |b: u8| matches!(b, b':' | b';' | b'=' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b'(' | b'[' | b'{');
        let is_after = |b: u8| {
            matches!(b, b'/' | b'\\' | b':' | b';' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b',' | b')' | b']' | b'}')
        };
        let mut from = 0usize;
        while let Some(rel) = hay[from..].find(needle) {
            let (start, end) = (from + rel, from + rel + needle.len());
            if (start == 0 || is_before(hay.as_bytes()[start - 1])) && (end == hay.len() || is_after(hay.as_bytes()[end])) {
                return true;
            }
            from = start + hay[start..].chars().next().map_or(1, char::len_utf8);
        }
        false
    };
    check(val, old) || (cfg!(windows) && check(&norm_win_for_match(val), &norm_win_for_match(old)))
}

fn dep_info_has_prereq_under(text: &str, dir: &str) -> bool {
    fn norm(s: &str) -> Cow<'_, str> {
        if cfg!(windows) { Owned(norm_win_for_match(s)) } else { Borrowed(s) }
    }
    let dir = norm(dir.trim_end_matches(['/', '\\']));
    if dir.is_empty() {
        return false;
    }
    let mut found = false;
    for_each_makefile_prereq(text, false, true, |tok| {
        let tok = norm(tok);
        if let Some(rest) = tok.strip_prefix(dir.as_ref())
            && rest.starts_with('/')
        {
            found = true;
            return true;
        }
        false
    });
    found
}

pub(super) enum DepRelocate {
    Unchanged,
    Rewritten,
    StaleEnvDep { rewritten: bool },
}

pub(super) fn relocate_dep_info_file(path: &Path, pairs: &[(String, String)]) -> Result<Result<DepRelocate, String>> {
    let (bytes, orig_mtime) = read_with_mtime(path)?;
    if bytes.contains(&0) {
        return Ok(Err("corrupted Cargo dep-info (NUL byte)".into()));
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(Err("corrupted Cargo dep-info (invalid UTF-8)".into()));
    };
    if text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).is_some_and(|l| !l.contains(':')) {
        return Ok(Err("corrupted Cargo dep-info (missing ':' separator)".into()));
    }
    if pairs.is_empty() {
        return Ok(Ok(Unchanged));
    }

    let mut dep_pairs = Vec::with_capacity(pairs.len() * 2);
    for (old, new) in pairs {
        let (old_esc, new_esc) = (old.replace(' ', "\\ "), new.replace(' ', "\\ "));
        if old_esc != *old {
            dep_pairs.push((old_esc, new_esc.clone()));
        }
        dep_pairs.push((old.clone(), new_esc));
    }
    dep_pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let (mut updated, mut stale_env_dep) = (String::with_capacity(text.len()), false);
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("# env-dep:") {
            // Never rewrite compile-time env-dep records; invalidate units whose baked value
            // references old_root because Cargo omits Cargo-managed env vars from `dep-*`.
            updated.push_str(line);
            if let Some((var, raw_val)) = rest.trim_end_matches(['\r', '\n']).split_once('=') {
                let val = unescape_env_dep_val(raw_val);
                // Exempt OUT_DIR when `.d` includes a file under that OUT_DIR (e.g. serde_core
                // `include!(concat!(env!("OUT_DIR"), "/private.rs"))`) to avoid a workspace-wide
                // cascade. Bounded assumption: a unit that both includes from OUT_DIR and reads
                // `env!("OUT_DIR")` at runtime is not distinguished from include-only consumers.
                if pairs.iter().any(|(old, _)| env_val_references_root(&val, old))
                    && !(var == "OUT_DIR" && dep_info_has_prereq_under(text, &val))
                {
                    stale_env_dep = true;
                }
            }
        } else {
            updated.push_str(&replace_pairs(line, &dep_pairs));
        }
    }
    let rewritten = if updated != text { write_relocated(path, updated.as_bytes(), orig_mtime)? } else { false };
    Ok(Ok(if stale_env_dep {
        StaleEnvDep { rewritten }
    } else if rewritten {
        Rewritten
    } else {
        Unchanged
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_pairs_respects_path_boundaries_on_sibling_prefixes() {
        let pairs = vec![("/proj/lines/main".to_string(), "/proj/lines/feat".to_string())];
        let line = "/proj/lines/main/out.rlib: /proj/lines/main/src/lib.rs /proj/lines/main-utils/src/lib.rs\n";
        let got = replace_pairs(line, &pairs);
        assert_eq!(got, "/proj/lines/feat/out.rlib: /proj/lines/feat/src/lib.rs /proj/lines/main-utils/src/lib.rs\n");
    }
}
