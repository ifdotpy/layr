//! Clang-native Direct Mode probe and macro analyzer (`layr-cc`).
//!
//! Consumes Clang's `-E -dD` active definitions and `-E -frewrite-includes` conditional stream
//! instead of re-implementing a C/C++ preprocessor lexer.

use super::clang::normalize_lexical;
use std::borrow::Cow;
<<<<<<< ours
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
||||||| base
use std::collections::HashSet;
=======
use std::collections::{HashMap, HashSet};
>>>>>>> theirs
use std::fs;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::str::from_utf8;

#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct IncludeProbe {
    pub(crate) is_next: bool,
    pub(crate) is_quoted: bool,
    pub(crate) name: String,
    pub(crate) include_stack: Vec<PathBuf>,
}

const PROBE_TARGETS: [&str; 3] = ["__has_include", "__has_include_next", "__has_embed"];

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct LangMode {
    pub(crate) raw: Option<bool>,
    pub(crate) seps: Option<bool>,
    pub(crate) slash: bool,
}

impl LangMode {
    pub(crate) fn from_std(cpp: bool, std: Option<&str>) -> Self {
        let s = if std == Some("-ansi") { Some(if cpp { "c++98" } else { "c89" }) } else { std };
        let v = s.and_then(|x| x.strip_prefix("gnu").or_else(|| x.strip_prefix('c')));
        let seps = match (s, v) {
            (Some(x), _) if x.starts_with("iso9899:") => Some(x == "iso9899:2024"),
            (_, Some(x)) if ["89", "90", "99", "11", "17", "18", "++98", "++03", "++11", "++0x"].contains(&x) => Some(false),
            (_, Some(x)) if ["23", "2x", "2y"].contains(&x) || x.starts_with("++") => Some(true),
            _ => None,
        };
        Self {
            raw: if cpp { Some(!matches!(v, Some("++98" | "++03"))) } else { None },
            seps,
            slash: cpp || !matches!(s, Some("c89" | "c90" | "iso9899:1990" | "iso9899:199409")),
        }
    }

    #[cfg(test)]
    pub(crate) fn cpp20() -> Self {
        Self::from_std(true, Some("c++20"))
    }
}

fn find_bytes(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

pub(crate) fn contains_bytes(h: &[u8], n: &[u8]) -> bool {
    n.is_empty() || find_bytes(h, n).is_some()
}

pub(crate) fn stderr_has_date_time(stderr: &[u8]) -> bool {
    contains_bytes(stderr, b"[-Wdate-time]")
}

/// Detect `#pragma clang/GCC diagnostic ignored "-Wdate-time"` or `"-Weverything"` in `-E` stdout.
pub(crate) fn stdout_has_date_time_pragma(stdout: &[u8]) -> bool {
    stdout.split(|&b| b == b'\n').any(|l| {
        let Some(mut r) = l.trim_ascii_start().strip_prefix(b"#").map(<[u8]>::trim_ascii_start) else { return false };
        let mut tok = |want: &[&[u8]]| {
            let e = take_ident(r, 0);
            want.contains(&&r[..e]) && {
                r = r[e..].trim_ascii_start();
                true
            }
        };
        if !(tok(&[b"pragma"]) && tok(&[b"clang", b"GCC"]) && tok(&[b"diagnostic"]) && tok(&[b"ignored"])) {
            return false;
        }
        let mut val = Vec::new();
        while r.first() == Some(&b'"') {
            let Some(end) = scan_quoted(r, 0) else { return true };
            if r[1..end - 1].contains(&b'\\') {
                return true;
            }
            val.extend_from_slice(&r[1..end - 1]);
            r = r[end..].trim_ascii_start();
        }
        matches!(val.as_slice(), b"-Wdate-time" | b"-Weverything")
    })
}

fn is_id(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_$".contains(&b) || b >= 0x80
}
fn is_num(b: &[u8], i: usize) -> bool {
    b[i].is_ascii_digit() || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
}
fn take_ident(b: &[u8], mut i: usize) -> usize {
    let s = i;
    while let Some(&c) = b.get(i) {
        if c == b'\\'
            && let Some(&u) = b.get(i + 1)
            && let Some(n) = (u == b'u').then_some(4).or_else(|| (u == b'U').then_some(8))
            && b.get(i + 2..i + 2 + n).is_some_and(|d| d.iter().all(u8::is_ascii_hexdigit))
        {
            i += 2 + n;
        } else if is_id(c) && (i > s || !c.is_ascii_digit()) {
            i += 1;
        } else {
            break;
        }
    }
    i
}

fn trim_u(b: &[u8]) -> &[u8] {
    from_utf8(b).map_or_else(|_| b.trim_ascii_start(), |s| s.trim_start().as_bytes())
}

fn raw_open(b: &[u8], i: usize) -> Option<(usize, &[u8])> {
    if !matches!(b.get(i), Some(b'R' | b'L' | b'u' | b'U')) {
        return None;
    }
    let q = i + [b"u8R\"".as_slice(), b"LR\"", b"uR\"", b"UR\"", b"R\""].into_iter().find(|p| b[i..].starts_with(p))?.len();
    let d = &b[q..q + b.get(q..)?.iter().position(|&c| c == b'(')?];
    (d.len() <= 16 && !d.iter().any(|&c| c.is_ascii_whitespace() || b")\\\x0b".contains(&c))).then_some((q + d.len() + 1, d))
}

fn find_raw_close(b: &[u8], i: usize, d: &[u8]) -> Option<usize> {
    let n = d.len();
    b.get(i..)?.windows(n + 2).position(|w| w[0] == b')' && &w[1..=n] == d && w[n + 1] == b'"').map(|p| i + p + n + 2)
}

fn normalize_newlines(bytes: &[u8]) -> Cow<'_, [u8]> {
    if !bytes.contains(&b'\r') {
        return Cow::Borrowed(bytes);
    }
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        let pair = matches!((bytes[i], bytes.get(i + 1)), (b'\r', Some(b'\n')) | (b'\n', Some(b'\r')));
        out.push(if pair || bytes[i] == b'\r' { b'\n' } else { bytes[i] });
        i += 1 + usize::from(pair);
    }
    Cow::Owned(out)
}

fn scan_quoted(b: &[u8], open: usize) -> Option<usize> {
    let q = *b.get(open)?;
    let (mut i, mut esc) = (open + 1, false);
    while let Some(&c) = b.get(i) {
        if c == b'\n' {
            return None;
        }
        i += 1;
        if esc {
            esc = false;
        } else if c == b'\\' {
            esc = true;
        } else if c == q {
            return Some(i);
        }
    }
    None
}

fn skip_pp_num(b: &[u8], start: usize, seps: Option<bool>) -> Option<usize> {
    let hex = b[start] == b'0' && matches!(b.get(start + 1), Some(b'x' | b'X'));
    let bin = b[start] == b'0' && matches!(b.get(start + 1), Some(b'b' | b'B'));
    let (mut i, mut prev_sep) = (start + 1, false);
    while let Some(&c) = b.get(i) {
        if c == b'\'' {
            let Some(&n) = b.get(i + 1) else { break };
            if n >= 0x80 || n == b'\\' {
                return None;
            }
            if n.is_ascii_alphanumeric() || n == b'_' {
                match seps {
                    Some(true) => {
                        i += 1;
                        prev_sep = true;
                        continue;
                    }
                    Some(false) => break,
                    None => return None,
                }
            }
            break;
        } else if c >= 0x80 || c == b'\\' {
            return None;
        } else if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
            if b"eEpP".contains(&c) && b.get(i + 1).is_some_and(|n| b"+-".contains(n)) {
                let valid_exp = if b"pP".contains(&c) { hex } else { !hex && !bin };
                if prev_sep || !valid_exp || !b.get(i + 2).is_some_and(u8::is_ascii_digit) {
                    return None;
                }
                i += 2;
            } else {
                i += 1;
            }
            prev_sep = false;
        } else {
            break;
        }
    }
    Some(i)
}

fn skip_lit_num(b: &[u8], i: usize, m: LangMode) -> Result<Option<usize>, ()> {
    if let Some((s, d)) = raw_open(b, i) {
        return match m.raw {
            Some(true) => find_raw_close(b, s, d).map(Some).ok_or(()),
            Some(false) => Ok(None),
            None => Err(()),
        };
    }
    if b"\"'".contains(&b[i]) {
        return scan_quoted(b, i).map(Some).ok_or(());
    }
    if is_num(b, i) {
        return skip_pp_num(b, i, m.seps).map(Some).ok_or(());
    }
    Ok(None)
}

fn match_paren(b: &[u8], open: usize, mode: LangMode) -> Option<usize> {
    let (mut d, mut i) = (0usize, open);
    while i < b.len() {
        if let Some(e) = skip_lit_num(b, i, mode).ok()? {
            i = e;
            continue;
        }
        let e = take_ident(b, i);
        if e > i {
            i = e;
            continue;
        }
        match b[i] {
            b'(' => d += 1,
            b')' if d == 1 => return Some(i),
            b')' => d -= 1,
            _ => {}
        }
        i += 1;
    }
    None
}

#[derive(PartialEq, Eq)]
enum Tok<'a> {
    Id(&'a str),
    Num(&'a str),
    Paste,
    VaOpt(Vec<Tok<'a>>),
    LP,
    RP,
    Comma,
    Other,
}

fn tokenize(s: &str, mode: LangMode) -> Option<Vec<Tok<'_>>> {
    use Tok::*;
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let c = b[i];
        let e = take_ident(b, i);
        if c.is_ascii_whitespace() {
            i += 1;
        } else if let Some(ne) = skip_lit_num(b, i, mode).ok()? {
            out.push(if is_num(b, i) { Num(&s[i..ne]) } else { Other });
            i = ne;
        } else if b[i..].starts_with(b"##") || b[i..].starts_with(b"%:%:") {
            out.push(Paste);
            i += if c == b'#' { 2 } else { 4 };
        } else if e > i {
            let id = &s[i..e];
            (!id.contains('\\')).then_some(())?;
            if id == "__VA_OPT__" {
                let lp = e + b[e..].iter().take_while(|c| c.is_ascii_whitespace()).count();
                if b.get(lp) == Some(&b'(') {
                    let cl = match_paren(b, lp, mode)?;
                    out.push(VaOpt(tokenize(&s[lp + 1..cl], mode)?));
                    i = cl + 1;
                } else {
                    out.push(VaOpt(Vec::new()));
                    i = e;
                }
            } else {
                out.push(Id(id));
                i = e;
            }
        } else {
            (c != b'\\').then_some(())?;
            out.push(match c {
                b'(' => LP,
                b')' => RP,
                b',' => Comma,
                _ => Other,
            });
            i += s[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    Some(out)
}

fn strip_parens<'a, 'b>(mut t: &'b [Tok<'a>]) -> &'b [Tok<'a>] {
    use Tok::*;
    while t.len() >= 2 && t[0] == LP && t[t.len() - 1] == RP {
        let mut d = 0usize;
        if !t.iter().enumerate().all(|(i, x)| {
            d = d + usize::from(*x == LP) - usize::from(*x == RP);
            d > 0 || i + 1 == t.len()
        }) {
            break;
        }
        t = &t[1..t.len() - 1];
    }
    t
}

pub(crate) struct DefineAnalysis {
    all_defined: HashSet<String>,
    hazardous: HashSet<String>,
    warning_wrappers: HashSet<String>,
    ambiguous_raw: bool,
}

fn end_lit<'a>(t: &Tok<'a>, ps: &[&str], all: &HashSet<String>) -> Option<&'a str> {
    match t {
        Tok::Id(id) if !ps.contains(id) && !all.contains(*id) => Some(id),
        Tok::Num(n) => Some(n),
        _ => None,
    }
}

#[derive(Default)]
struct TargetIndex<'a> {
    haz: HashSet<&'a str>,
    pre: HashSet<&'a str>,
    suf: HashSet<&'a str>,
    by_b: HashMap<u8, Vec<&'a str>>,
    lens: Vec<usize>,
}

impl<'a> TargetIndex<'a> {
    fn add(&mut self, t: &'a str, h: bool) {
        if !h || self.haz.insert(t) {
            self.by_b.entry(t.as_bytes()[0]).or_default().push(t);
            for &k in &self.lens {
                self.pre.extend(t.get(..k));
                self.suf.extend(t.len().checked_sub(k).and_then(|o| t.get(o..)));
            }
        }
    }
    fn matches(&self, p: Option<&str>, q: Option<&str>) -> bool {
        p.is_none_or(|x| self.pre.contains(x))
            && q.is_none_or(|x| self.suf.contains(x))
            && match (p, q) {
                (Some(p), Some(q)) => {
                    self.by_b.get(&p.as_bytes()[0]).is_some_and(|v| v.iter().any(|s| s.starts_with(p) && s.ends_with(q)))
                }
                _ => true,
            }
    }
}

fn collect_lens(t: &[Tok<'_>], lens: &mut Vec<usize>) {
    for x in t {
        match x {
            Tok::Id(s) | Tok::Num(s) => lens.push(s.len()),
            Tok::VaOpt(inner) => collect_lens(inner, lens),
            _ => {}
        }
    }
}

fn exempt_concat(t: &[Tok<'_>], ci: usize, ps: &[&str], all: &HashSet<String>, idx: &TargetIndex<'_>) -> bool {
    use Tok::*;
    if t.get(ci + 1) != Some(&LP) {
        return false;
    }
    let (mut d, mut comma, mut n) = (0usize, 0usize, 0usize);
    for (j, x) in t.iter().enumerate().skip(ci + 1) {
        match x {
            LP => d += 1,
            RP if d == 1 => {
                d = 0;
                break;
            }
            RP => d -= 1,
            Comma if d == 1 => {
                comma = j;
                n += 1;
            }
            _ => {}
        }
    }
    d == 0 && n == 1 && matches!(&t[ci + 2..comma], [Id(a)] if !ps.contains(a) && !all.contains(*a) && !idx.pre.contains(*a))
}

fn toks_haz(t: &[Tok<'_>], name: &str, ps: &[&str], all: &HashSet<String>, pc: &HashSet<&str>, idx: &TargetIndex<'_>) -> bool {
    use Tok::*;
    let mut i = 0;
    while i < t.len() {
        match &t[i] {
            VaOpt(inner) => {
                if (i > 0 && t[i - 1] == Paste) || t.get(i + 1) == Some(&Paste) || toks_haz(inner, name, ps, all, pc, idx) {
                    return true;
                }
                i += 1;
            }
            Paste => {
                if i == 0 || i + 1 >= t.len() {
                    return true;
                }
                let (mut st, mut en) = (i - 1, i + 1);
                while t.get(en + 1) == Some(&Paste) {
                    if en + 2 >= t.len() {
                        return true;
                    }
                    en += 2;
                }
                if t[st] == Comma {
                    if en == st + 2 {
                        i = en + 1;
                        continue;
                    }
                    st += 2;
                }
                if t[st..=en].iter().any(|x| matches!(x, VaOpt(_)) || matches!(x, Id(id) if PROBE_TARGETS.contains(id)))
                    || idx.matches(end_lit(&t[st], ps, all), end_lit(&t[en], ps, all))
                {
                    return true;
                }
                i = en + 1;
            }
            Id(id) => {
                if PROBE_TARGETS.contains(id)
                    || (idx.haz.contains(id)
                        && *id != name
                        && !ps.contains(id)
                        && !(pc.contains(id) && exempt_concat(t, i, ps, all, idx)))
                {
                    return true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

pub(crate) fn analyze_defines(dd: &str, mode: LangMode) -> DefineAnalysis {
    use Tok::*;
    let b = dd.as_bytes();
    let (mut all_defined, mut multi, mut defs, mut start, mut ambiguous_raw) =
        (HashSet::new(), HashSet::new(), Vec::new(), 0, false);
    while start < b.len() {
<<<<<<< ours
        let nl = b[start..].iter().position(|&c| c == b'\n').map_or(b.len(), |r| start + r);
        let mut i = if mode.raw != Some(false) && contains_bytes(&b[start..nl], b"R\"") { start } else { nl };
        while i < b.len() && b[i] != b'\n' {
            i = if let Some((s, d)) = raw_open(b, i) {
                if mode.raw == Some(true) {
                    find_raw_close(b, s, d).unwrap_or(b.len())
                } else {
                    ambiguous_raw = true;
                    b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |r| i + r)
                }
            } else {
                match skip_lit_num(b, i, mode) {
                    Ok(Some(ne)) => ne,
                    Ok(None) => take_ident(b, i).max(i + 1),
                    Err(()) => {
||||||| base
        let mut i = start;
        if mode.raw != Some(false) {
            while i < b.len() && b[i] != b'\n' {
                i = if let Some((s, d)) = raw_open(b, i) {
                    if mode.raw == Some(true) {
                        find_raw_close(b, s, d).unwrap_or(b.len())
                    } else {
=======
        let mut i = start;
        if mode.raw != Some(false) {
            while i < b.len() && b[i] != b'\n' {
                i = if matches!(b[i], b'R' | b'L' | b'u' | b'U')
                    && let Some((s, d)) = raw_open(b, i)
                {
                    if mode.raw == Some(true) {
                        find_raw_close(b, s, d).unwrap_or(b.len())
                    } else {
>>>>>>> theirs
                        ambiguous_raw = true;
                        b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |r| i + r)
                    }
                }
            };
        }
        let line = &dd[start..i];
        start = i.saturating_add(1);
        let Some(rest) = line.strip_prefix("#define ").map(str::trim_start) else { continue };
        let ne = take_ident(rest.as_bytes(), 0);
        if ne == 0 {
            continue;
        }
        let name = &rest[..ne];
        if !all_defined.insert(name.to_owned()) {
            multi.insert(name);
        }
        let tail = &rest[ne..];
        let (params, var, body) = if let Some(lp) = tail.strip_prefix('(') {
            if let Some((rp, rb)) = lp.split_once(')') {
                let mut v = false;
                let ps = rp
                    .split(',')
                    .filter_map(|p| match p.trim() {
                        "" => None,
                        "..." => {
                            v = true;
                            Some("__VA_ARGS__")
                        }
                        s => Some(s.strip_suffix("...").map_or(s, |n| {
                            v = true;
                            n.trim()
                        })),
                    })
                    .collect();
                (Some(ps), v, Some(rb.trim()))
            } else {
                (Some(Vec::new()), true, None)
            }
        } else {
            (None, false, Some(tail.trim()))
        };
        defs.push((name, params, var, body.and_then(|s| tokenize(s, mode))));
    }
    let (mut pc, mut ch) = (HashSet::<&str>::new(), true);
    while ch {
        ch = false;
        for (name, ps, var, toks) in &defs {
            if !multi.contains(name)
                && !var
                && matches!((ps.as_deref(), toks.as_deref()),
                (Some([p0, p1]), Some(t)) if p0 != p1 && (
                    matches!(t, [Id(a), Paste, Id(b)] if a == p0 && b == p1)
                    || matches!(t, [Id(o), LP, Id(a), Comma, Id(b), RP] if pc.contains(o) && a == p0 && b == p1)
                ))
                && pc.insert(name)
            {
                ch = true;
            }
        }
    }
    let mut warning_wrappers = HashSet::new();
    if !all_defined.contains("__has_warning") {
        for (name, ps, var, toks) in &defs {
            if !multi.contains(name)
                && !var
                && let (Some([p0]), Some(t)) = (ps.as_deref(), toks.as_deref())
                && let [Id("__has_warning"), LP, arg @ .., RP] = strip_parens(t)
                && matches!(strip_parens(arg), [Id(a)] if a == p0)
            {
                warning_wrappers.insert((*name).to_owned());
            }
        }
    }
    let mut lens = Vec::new();
    defs.iter().filter_map(|d| d.3.as_deref()).for_each(|t| collect_lens(t, &mut lens));
    lens.sort_unstable();
    lens.dedup();
    let mut idx = TargetIndex { lens, ..Default::default() };
    PROBE_TARGETS.into_iter().for_each(|t| idx.add(t, false));
    let (mut rem, mut ch) = ((0..defs.len()).collect::<Vec<_>>(), true);
    while ch {
        ch = false;
        rem.retain(|&i| {
            let (n, ps, _, toks) = &defs[i];
            !idx.haz.contains(n)
                && !(toks.as_deref().is_none_or(|t| toks_haz(t, n, ps.as_deref().unwrap_or(&[]), &all_defined, &pc, &idx)) && {
                    idx.add(n, true);
                    ch = true;
                    true
                })
        });
    }
    let hazardous = idx.haz.into_iter().map(str::to_owned).collect();
    DefineAnalysis { all_defined, hazardous, warning_wrappers, ambiguous_raw }
}

pub(crate) fn parse_line_marker(m: &str) -> Option<(&str, Option<&str>)> {
    let (f, fl) = m.split_once('"')?.1.split_once('"')?;
    (!f.contains('\\') && fl.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_whitespace()))
        .then_some((f, fl.split_whitespace().next()))
}

pub(crate) fn is_virt(p: &str) -> bool {
    matches!(p, "<built-in>" | "<command line>" | "<command-line>")
}
pub(crate) fn is_virt_path(p: &Path) -> bool {
    p.to_str().is_some_and(is_virt)
}
fn same_path(a: &Path, b: &Path, memo: &mut HashMap<OsString, Option<PathBuf>>) -> bool {
    a.as_os_str() == b.as_os_str()
        || (!is_virt_path(a) && !is_virt_path(b) && {
            let mut c = |p: &Path| {
                memo.get(p.as_os_str()).cloned().unwrap_or_else(|| {
                    let v = fs::canonicalize(p).ok();
                    memo.insert(p.as_os_str().to_owned(), v.clone());
                    v
                })
            };
            matches!((c(a), c(b)), (Some(ca), Some(cb)) if ca == cb)
        })
}
fn unclosed_cmt(b: &[u8]) -> bool {
    b.windows(2).rposition(|w| w == b"/*").is_some_and(|o| !contains_bytes(&b[o + 2..], b"*/"))
}

fn skip_ws_cmts(b: &[u8], mut i: usize, slash: bool) -> Option<usize> {
    while i < b.len() {
        let r = &b[i..];
        let t = trim_u(r);
        if t.len() < r.len() {
            i = b.len() - t.len();
        } else if r.starts_with(b"/*") {
            i += find_bytes(&r[2..], b"*/")? + 4;
        } else if slash && r.starts_with(b"//") {
            i = r[2..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + 2 + p);
        } else {
            break;
        }
    }
    Some(i)
}

fn parse_hdr_arg(b: &[u8], lp: usize, angle: bool, slash: bool) -> Option<(bool, &str, usize)> {
    let i = skip_ws_cmts(b, lp + 1, slash)?;
    let (q, cl) = match b.get(i)? {
        b'"' => (true, b'"'),
        b'<' if angle => (false, b'>'),
        _ => return None,
    };
    let end = i + 1 + b.get(i + 1..)?.iter().position(|&c| c == cl)?;
    let p = from_utf8(&b[i + 1..end]).ok()?;
    let rp = skip_ws_cmts(b, end + 1, slash)?;
    let bad = p.is_empty()
        || (!q && p.contains('<'))
        || ["\\", "\"", "\n", "\r", "\0", "/*", "//", "??", "%:"].iter().any(|x| p.contains(x));
    (!bad && b.get(rp) == Some(&b')')).then_some((q, p, rp))
}

fn scan_disabled_block(
    mut lines: &[&[u8]],
    stack: &[PathBuf],
    defs: &DefineAnalysis,
    mode: LangMode,
    probes: &mut Vec<IncludeProbe>,
) -> bool {
    (|| -> Option<()> {
        let chk = |ok: bool| ok.then_some(());
        if lines.last().is_some_and(|l| l.trim_ascii() == b"#endif") {
            lines = &lines[..lines.len() - 1];
        }
        if lines.len() >= 2 && lines[0].trim_ascii() == b"#if 0" {
            lines = &lines[1..];
        }
        let raw = lines.join(&b'\n');
        chk(!raw.is_empty() && !raw.contains(&0))?;
        let (mut sp, mut i) = (Vec::with_capacity(raw.len()), 0);
        while i < raw.len() {
            if raw[i] == b'\\' {
                if raw.get(i + 1) == Some(&b'\n') {
                    i += 2;
                    continue;
                }
                let j = i + 1 + raw[i + 1..].iter().take_while(|c| b" \t\x0b\x0c".contains(c)).count();
                if j > i + 1 && raw.get(j) == Some(&b'\n') {
                    return None;
                }
            }
            sp.push(raw[i]);
            i += 1;
        }
        chk(!contains_bytes(&sp, b"??") && !contains_bytes(&sp, b"%:"))?;
        let b = sp.get(skip_ws_cmts(&sp, 0, mode.slash)?..)?.strip_prefix(b"#")?;
        let mut k = skip_ws_cmts(b, 0, mode.slash)?;
        let ke = take_ident(b, k);
        chk(matches!(&b[k..ke], b"if" | b"elif"))?;
        k = ke;
        while k < b.len() {
            k = skip_ws_cmts(b, k, mode.slash)?;
            let Some(&c) = b.get(k) else { break };
            if c == b'"' || (mode.raw != Some(false) && raw_open(b, k).is_some()) {
                return None;
            }
            if let Some(ne) = skip_lit_num(b, k, mode).ok()? {
                k = ne;
                continue;
            }
            let e = take_ident(b, k);
            if e == k {
                chk(c != b'\\')?;
                k += 1;
                continue;
            }
            let id = from_utf8(&b[k..e]).ok()?;
            let j = skip_ws_cmts(b, e, mode.slash)?;
            if id == "defined" {
                let (s, rp_req) = if b.get(j) == Some(&b'(') { (skip_ws_cmts(b, j + 1, mode.slash)?, true) } else { (j, false) };
                let ie = take_ident(b, s);
                chk(ie > s && !b[s..ie].contains(&b'\\'))?;
                k = if rp_req {
                    let rp = skip_ws_cmts(b, ie, mode.slash)?;
                    (b.get(rp) == Some(&b')')).then_some(rp + 1)?
                } else {
                    ie
                };
            } else if id == "__has_embed" || id.contains('\\') || defs.hazardous.contains(id) {
                return None;
            } else if matches!(id, "__has_include" | "__has_include_next") {
                let (is_quoted, path, cl) = parse_hdr_arg(b, (b.get(j) == Some(&b'(')).then_some(j)?, true, mode.slash)?;
                probes.push(IncludeProbe {
                    is_next: id == "__has_include_next",
                    is_quoted,
                    name: path.into(),
                    include_stack: stack.to_vec(),
                });
                k = cl + 1;
            } else if ((id == "__has_warning" && !defs.all_defined.contains("__has_warning"))
                || defs.warning_wrappers.contains(id))
                && b.get(j) == Some(&b'(')
                && let Some((true, _, cl)) = parse_hdr_arg(b, j, false, mode.slash)
            {
                k = cl + 1;
            } else {
                k = e;
            }
        }
        Some(())
    })()
    .is_some()
}

fn line_splice(l: &[u8]) -> Option<usize> {
    let e = l.iter().rposition(|b| !b" \t\x0b\x0c".contains(b)).map_or(0, |p| p + 1);
    l[..e].strip_suffix(b"??/").or_else(|| l[..e].strip_suffix(b"\\")).map(<[u8]>::len)
}

#[derive(Default)]
struct Lex {
    cmt: bool,
    raw: Option<Vec<u8>>,
    lcmt: bool,
}

impl Lex {
    fn open(&self) -> bool {
        self.cmt || self.lcmt || self.raw.is_some()
    }
    fn step(&mut self, line: &[u8], mode: LangMode) -> bool {
        if self.lcmt {
            self.lcmt = line_splice(line).is_some();
            return true;
        }
        let mut i = 0;
        while i < line.len() {
            if let Some(d) = self.raw.as_deref() {
                let Some(end) = find_raw_close(line, i, d) else { return true };
                self.raw = None;
                i = end;
            } else if self.cmt {
                let Some(r) = find_bytes(&line[i..], b"*/") else { return true };
                self.cmt = false;
                i += r + 2;
            } else if line[i..].starts_with(b"/*") {
                self.cmt = true;
                i += 2;
            } else if mode.slash && line[i..].starts_with(b"//") {
                self.lcmt = line_splice(line).is_some();
                return true;
            } else if mode.raw != Some(false)
                && let Some((body, d)) = raw_open(line, i)
            {
                if mode.raw == Some(true) {
                    self.raw = Some(d.to_vec());
                    i = body;
                } else {
                    return false;
                }
            } else if b"\"'".contains(&line[i]) {
                i = scan_quoted(line, i).unwrap_or(line.len());
            } else if is_num(line, i) {
                let Some(ne) = skip_pp_num(line, i, mode.seps) else { return false };
                i = ne;
            } else {
                i = take_ident(line, i).max(i + 1);
            }
        }
        true
    }
}

/// Parse Clang `-E -dD` and `-E -frewrite-includes` output, returning `(probes, ok)` so partial
/// probes remain available as search witnesses even when `ok == false`.
pub(crate) fn scan_clang_rewrite(cwd: &Path, dd_stdout: &str, rw_stdout: &[u8], mode: LangMode) -> (Vec<IncludeProbe>, bool) {
    const DIS_ON: &[u8] = b"#if 0 /* disabled by -frewrite-includes */";
    const DIS_OFF: &[u8] = b"#endif /* disabled by -frewrite-includes */";
    let defs = analyze_defines(dd_stdout, mode);
    let norm = normalize_newlines(rw_stdout);
    let (mut probes, mut stack, mut ok) = (Vec::new(), Vec::<PathBuf>::new(), true);
    let (mut dis, mut lx, mut cont, mut memo) = (None::<Vec<&[u8]>>, Lex::default(), false, HashMap::new());
    for mut line in norm.split(|&b| b == b'\n') {
        if let Some(blk) = &mut dis {
            if line == DIS_ON {
                ok = false;
            } else if line == DIS_OFF {
                let real: Vec<_> = stack.iter().filter(|p| !is_virt_path(p)).cloned().collect();
                ok &= !real.is_empty() && scan_disabled_block(&take(blk), &real, &defs, mode, &mut probes);
                dis = None;
            } else {
                blk.push(line);
            }
            continue;
        }
        if line == DIS_ON {
            ok &= !lx.open() && !cont;
            dis = Some(Vec::new());
            continue;
        }
        if line == DIS_OFF {
            ok = false;
            continue;
        }
        if lx.cmt {
            let Some(r) = find_bytes(line, b"*/") else { continue };
            lx.cmt = false;
            line = &line[r + 2..];
        } else if lx.open() || cont {
            ok &= lx.step(line, mode);
            cont = !lx.open() && line_splice(line).is_some();
            continue;
        }
        if let Some(m) = line.strip_prefix(b"# ").filter(|m| m.first().is_some_and(u8::is_ascii_digit)) {
            if let Some((f, kind)) = from_utf8(m).ok().and_then(parse_line_marker) {
                let fp = if is_virt(f) { PathBuf::from(f) } else { normalize_lexical(&cwd.join(f)) };
                match kind {
                    Some("1") => stack.push(fp),
                    Some("2") => ok &= stack.pop().is_some() && stack.last().is_some_and(|t| same_path(t, &fp, &mut memo)),
                    _ if stack.is_empty() || (stack.len() == 1 && is_virt_path(&stack[0])) => stack = vec![fp],
                    _ => ok &= same_path(stack.last().unwrap(), &fp, &mut memo),
                }
            } else {
                ok = false;
            }
            continue;
        }
        if line.iter().all(|&c| c < 0x80 && !matches!(c, b'#' | b'%' | b'?' | b'/' | b'"' | b'\'' | b'\\' | b'+' | b'-')) {
            continue;
        }
        let t = line.trim_ascii();
        if t.ends_with(b"evaluated by -frewrite-includes */") || t.ends_with(b"expanded by -frewrite-includes */") {
            continue;
        }
        let sp = line_splice(line);
        let ws = |p| skip_ws_cmts(line, p, false);
        let mut lex = true;
        if let Some(pos) = ws(0) {
            let r = &line[pos..];
            if let Some(p) = [b"#".as_slice(), b"%:", b"??="].into_iter().find(|p| r.starts_with(p)) {
                if let Some(kp) = ws(pos + p.len()) {
                    let ke = take_ident(line, kp);
                    match &line[kp..ke] {
                        b"if" | b"elif" => ok = false,
                        b"warning" => (ok, lex) = (ok && sp.is_none() && !unclosed_cmt(&line[ke..]), false),
                        b"pragma" => {
                            ok &= sp.is_none();
                            match ws(ke) {
                                Some(s) if &line[s..take_ident(line, s)] == b"mark" => {
                                    (ok, lex) = (ok && !unclosed_cmt(&line[s..]), false);
                                }
                                None => ok = false,
                                _ => {}
                            }
                        }
                        b"define" | b"error" => {}
                        _ if sp.is_some() => ok = false,
                        _ => {}
                    }
                } else {
                    ok = false;
                }
            } else if sp.is_some() && matches!(r.first(), Some(b'%' | b'?')) {
                ok = false;
            }
        }
        if lex {
            ok &= lx.step(line, mode);
            cont = !lx.open() && sp.is_some_and(|cut| ws(0) != Some(cut));
        }
    }
    (probes, ok && !defs.ambiguous_raw && dis.is_none() && !lx.cmt && lx.raw.is_none() && stack.len() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_define_hazards_pure_concat_and_va_opt() {
        let mode = LangMode::cpp20();
        let safe_dd = "\
#define BUILDFLAG_CAT_INDIRECT(a, b) a ## b
#define BUILDFLAG_CAT(a, b) BUILDFLAG_CAT_INDIRECT(a, b)
#define BUILDFLAG(flag) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, flag)())
#define UPRV_HAS_WARNING(x) __has_warning(x)
#define SK_ABORT(fmt, ...) abort(fmt, ##__VA_ARGS__)
#define BASE_IS_EMPTY(...) BASE_INTERNAL_IS_##__VA_OPT__(NON_)##EMPTY
#define INT64_C(v) (v ## LL)
";
        let defs = analyze_defines(safe_dd, mode);
        assert!(defs.hazardous.contains("BUILDFLAG_CAT_INDIRECT"));
        assert!(defs.hazardous.contains("BUILDFLAG_CAT"));
        assert!(!defs.hazardous.contains("BUILDFLAG"));
        assert!(!defs.hazardous.contains("SK_ABORT"));
        assert!(defs.hazardous.contains("BASE_IS_EMPTY"));
        assert!(!defs.hazardous.contains("INT64_C"));
        assert!(defs.warning_wrappers.contains("UPRV_HAS_WARNING"));

        let bad_dd = "\
#define CAT(a, b) a ## b
#define CHECK CAT(__has_, include)
#define Y CHECK(\"opt.h\")
#define F(x, y) CAT(x, y)()
#define BUILDFLAG_CAT(a, b) a ## b
#define BUILDFLAG_INTERNAL_X() __has_include(\"opt.h\")
#define BUILDFLAG(flag) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, flag)())
#define MULTI_W(x) __has_warning(x)
#define MULTI_W(x) 0
";
        let bad = analyze_defines(bad_dd, mode);
        for h in ["CAT", "CHECK", "Y", "F", "BUILDFLAG_INTERNAL_X", "BUILDFLAG"] {
            assert!(bad.hazardous.contains(h), "expected {h} in hazardous: {:?}", bad.hazardous);
        }
        assert!(!bad.warning_wrappers.contains("MULTI_W"));

        // P1-1: $, non-ASCII UTF-8, and UCNs (including normalized UCN matching).
        let id_dd = "\
#define $H __has_include(\"opt.h\")
#define \u{00e9} __has_include(\"opt.h\")
#define ПРОВЕРКА __has_include(\"opt.h\")
#define \\u00e8 __has_include(\"opt.h\")
#define \\U000000ea __has_include(\"opt.h\")
";
        let id_defs = analyze_defines(id_dd, mode);
        for h in ["$H", "\u{00e9}", "ПРОВЕРКА", "\\u00e8", "\\U000000ea"] {
            assert!(id_defs.hazardous.contains(h), "expected {h} in hazardous: {:?}", id_defs.hazardous);
        }

        // P2-5: C++ raw strings (single-line and multiline) and C17 digit-sep vs char literal.
        let raw_dd = "\
#define X R\"x(\")x\", __has_include(<opt.h>), R\"(\")\"
#define ML R\"d(
\"
)d\", __has_include(<opt.h>)
";
        let raw_defs = analyze_defines(raw_dd, mode);
        assert!(raw_defs.hazardous.contains("X"));
        assert!(raw_defs.hazardous.contains("ML"));

        let c17_dd = "#define SND(a,b,c) b\n#define M SND(1'a', __has_include(<opt.h>), '\\'')\n";
        assert!(analyze_defines(c17_dd, LangMode::from_std(false, Some("c17"))).hazardous.contains("M"));
        assert!(analyze_defines(c17_dd, LangMode::from_std(false, None)).hazardous.contains("M"));
    }

    #[test]
    fn scans_rewrite_blocks_stacks_sentinels_and_desync_guards() {
        let cwd = Path::new("/repo/out");
        let mode = LangMode::cpp20();
        let dd = "#define UPRV_HAS_WARNING(x) __has_warning(x)\n#define H __has_include(\"x.h\")\n#define \\u00e9 __has_include(\"x.h\")\n";
        let rw = b"\
# 1 \"<built-in>\"
# 1 \"main.cc\"
#if 0 /* disabled by -frewrite-includes */
#if __has_include(<stdint.h>)
#endif
#endif /* disabled by -frewrite-includes */
#if 0 /* disabled by -frewrite-includes */
#if 0
#elif UPRV_HAS_WARNING(\"-Wimplicit-fallthrough\") && !defined(H) && __has_include(\"opt.h\")
#endif
#endif /* disabled by -frewrite-includes */
# 1 \"sub/a.h\" 1
#if 0 /* disabled by -frewrite-includes */
#if /* cmt */ __has_include_next(<float.h>) // tail
#endif
#endif /* disabled by -frewrite-includes */
# 2 \"main.cc\" 2
";
        let (probes, ok) = scan_clang_rewrite(cwd, dd, rw, mode);
        assert!(ok);
        assert_eq!(
            probes,
            vec![
                IncludeProbe {
                    is_next: false,
                    is_quoted: false,
                    name: "stdint.h".into(),
                    include_stack: vec![PathBuf::from("/repo/out/main.cc")],
                },
                IncludeProbe {
                    is_next: false,
                    is_quoted: true,
                    name: "opt.h".into(),
                    include_stack: vec![PathBuf::from("/repo/out/main.cc")],
                },
                IncludeProbe {
                    is_next: true,
                    is_quoted: false,
                    name: "float.h".into(),
                    include_stack: vec![PathBuf::from("/repo/out/main.cc"), PathBuf::from("/repo/out/sub/a.h")],
                },
            ]
        );

        for bad_rw in [
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if H\n#endif\n#endif /* disabled by -frewrite-includes */\n".as_slice(),
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if \\u00e9\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_\\ \t\ninclude(<x.h>)\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_embed(\"x\")\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#pragma mark - see src/*.h\n",
            b"# 1 \"main.cc\"\n#warning see src/*.h\n",
            b"# 1 \"main.cc\"\n/**/ #pragma mark foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#pragma /**/ mark foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n%:pragma mark foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#pragma mark foo ??/\n/*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#warning foo \\\n/*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#war\\\nning foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n/**/ #warning foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n# /**/ warning foo /*\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#elif __has_include(\"opt.h\")\n",
            b"# 1 \"main.cc\"\n%:if __has_include(\"opt.h\")\n%:endif\n",
            b"# 1 \"main.cc\"\n%:elif __has_include(\"opt.h\")\n",
            b"# 1 \"main.cc\"\n/**/ #if __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#i\\\nf __has_include(\"opt.h\")\n#endif\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if \"a/*b\"\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if ??=\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_include(<a/**/b.h>)\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_include(<a//b.h>)\n#endif\n#endif /* disabled by -frewrite-includes */\n",
        ] {
            assert!(!scan_clang_rewrite(cwd, dd, bad_rw, mode).1, "expected reject for {:?}", String::from_utf8_lossy(bad_rw));
        }

        // P2-6: C89/C90/C94 strict mode does not treat // as a line comment.
        let c89_rw = b"# 1 \"main.c\"\n#if 0 /* disabled by -frewrite-includes */\n#if (4 //**/ 2) && __has_include(\"opt.h\")\n#endif\n#endif /* disabled by -frewrite-includes */\n";
        let (c89_probes, c89_ok) = scan_clang_rewrite(cwd, "", c89_rw, LangMode::from_std(false, Some("c89")));
        assert!(c89_ok);
        assert_eq!(c89_probes.len(), 1);
        assert_eq!(c89_probes[0].name, "opt.h");

        // P2-5: C17 direct #if with 1'a' finds __has_include(<opt.h>).
        let c17_rw = b"# 1 \"main.c\"\n#if 0 /* disabled by -frewrite-includes */\n#if SND(1'a', __has_include(<opt.h>), '\\'')\n#endif\n#endif /* disabled by -frewrite-includes */\n";
        let (c17_probes, c17_ok) = scan_clang_rewrite(cwd, "", c17_rw, LangMode::from_std(false, Some("c17")));
        assert!(c17_ok);
        assert_eq!(c17_probes.len(), 1);
        assert_eq!(c17_probes[0].name, "opt.h");

        // P3-12: only `ignored` diagnostic pragmas trigger passthrough.
        assert!(stderr_has_date_time(b"a.cc:1:1: warning: ... [-Wdate-time]\n"));
        assert!(stdout_has_date_time_pragma(b"#pragma clang diagnostic ignored \"-Wdate-time\"\n"));
        assert!(stdout_has_date_time_pragma(b"#pragma clang diagnostic ignored \"-Wdate\" \"-time\"\n"));
        assert!(stdout_has_date_time_pragma(b"#pragma GCC diagnostic ignored \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic ignored \"-Wunused\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic warning \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic error \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic default \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic fatal \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma message(\"diagnostic ignored -Weverything\")\n"));

        // Round 6 P3-1: skip_pp_num rejects ambiguous exponents, separators, non-ASCII, and UCNs.
        for bad_num in [
            "0x1'e+H",
            "0x1'E-H",
            "0x1'p+H",
            "1'e+H",
            "1'é'",
            "1'\\u00e9'",
            "1\u{00a0}'a'",
            "0x1e+H",
            "0x1e+5",
            "1p+H",
            "1p+5",
            "1e+'5'",
        ] {
            let rw = format!(
                "# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if ({bad_num})\n#endif\n#endif /* disabled by -frewrite-includes */\n"
            );
            assert!(!scan_clang_rewrite(cwd, "", rw.as_bytes(), mode).1, "expected reject for pp-num {bad_num:?}");
            let dd = format!("#define M ({bad_num})\n");
            assert!(analyze_defines(&dd, mode).hazardous.contains("M"), "expected hazardous macro for {bad_num:?}");
        }
        let ok_num_rw = b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if 1e+5 + 1.5E-10 + 0x1p+3 + 0x1.fp-4 + 1'000'000 + 0xDEAD'BEEF + 1'0e+5\n#endif\n#endif /* disabled by -frewrite-includes */\n";
        assert!(scan_clang_rewrite(cwd, "", ok_num_rw, mode).1, "valid numeric literals must be accepted");
        let ok_num_dd = "#define OK_NUM (1e+5 + 1.5E-10 + 0x1p+3 + 0x1.fp-4 + 1'000'000 + 0xDEAD'BEEF + 1'0e+5)\n";
        let ok_defs = analyze_defines(ok_num_dd, mode);
        assert!(!ok_defs.ambiguous_raw && !ok_defs.hazardous.contains("OK_NUM"));
    }

    #[test]
    fn worklist_matches_reference_closure_and_scales_linearly() {
        let mode = LangMode::cpp20();
        let dd = "\
#define CAT1(a, b) a ## b
#define CAT2(a, b) CAT1(a, b)
#define CAT_PASTE(a, b) PRE_##a##_SUF
#define USE_SAFE(x) CAT2(SAFE_, x)
#define USE_LATE(x) CAT2(LATE_PRE_, x)
#define USE_EXEMPT_SELF(x) CAT2(EX_, x)
#define PASTE_BOTH() (PRE_ ## _END)
#define PASTE_PRE(p) (ONLY_ ## p)
#define PASTE_SUF(p) (p ## _ONLY)
#define LATE_PRE_TARGET() __has_include(\"x.h\")
#define EX_TARGET() __has_include(\"y.h\")
#define PRE_MID_END() __has_include(\"z.h\")
#define ONLY_MID() __has_include(\"a.h\")
#define MID_ONLY() __has_include(\"b.h\")
#define UTF8_\u{00e9}() __has_include(\"u.h\")
#define UTF8_PASTE(p) (UTF8_ ## p)
#define $DOLLAR() __has_include(\"d.h\")
#define USE_DOLLAR() $DOLLAR()
#define DUP_OK() 1
#define DUP_OK() __has_include(\"dup.h\")
#define USE_DUP() DUP_OK()
#define SAFE_BAR() 1
#define BAR_RAW \"foo\"
";
        let defs = analyze_defines(dd, mode);
        for want in [
            "CAT1",
            "CAT2",
            "USE_LATE",
            "USE_EXEMPT_SELF",
            "PASTE_BOTH",
            "PASTE_PRE",
            "PASTE_SUF",
            "LATE_PRE_TARGET",
            "EX_TARGET",
            "PRE_MID_END",
            "ONLY_MID",
            "MID_ONLY",
            "UTF8_\u{00e9}",
            "UTF8_PASTE",
            "$DOLLAR",
            "USE_DOLLAR",
            "DUP_OK",
            "USE_DUP",
        ] {
            assert!(defs.hazardous.contains(want), "missing hazardous {want}: {:?}", defs.hazardous);
        }
        for safe in ["USE_SAFE", "SAFE_BAR", "BAR_RAW", "CAT_PASTE"] {
            assert!(!defs.hazardous.contains(safe), "unexpected hazardous {safe}");
        }
        let mut big = String::with_capacity(512 * 1024);
        big.push_str("#define B_CAT1(a, b) a ## b\n#define B_CAT2(a, b) B_CAT1(a, b)\n");
        for i in 0..8_000 {
            big.push_str(&format!("#define SAFE_{i} ({i} + 1)\n"));
        }
        for i in 0..2_000 {
            big.push_str(&format!("#define PASTE_{i}(x) (B_PRE_{i}_ ## x)\n#define USE_{i}(x) B_CAT2(B_U_{i}_, x)\n"));
        }
        big.push_str("#define TRIGGER_HAZ() __has_include(\"t.h\")\n#define B_PRE_42_X() __has_include(\"p.h\")\n");
        let t0 = std::time::Instant::now();
        let res = analyze_defines(&big, mode);
        let dt = t0.elapsed();
        assert!(res.hazardous.contains("TRIGGER_HAZ") && res.hazardous.contains("PASTE_42") && !res.hazardous.contains("SAFE_0"));
        assert!(dt.as_secs_f64() < 1.0, "analyze_defines took too long: {dt:?}");
    }
}
