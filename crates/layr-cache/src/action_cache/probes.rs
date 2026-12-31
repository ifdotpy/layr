//! Clang-native Direct Mode probe and macro analyzer (`layr-cc`).
//!
//! Consumes Clang's `-E -dD` active definitions and `-E -frewrite-includes` conditional stream
//! instead of re-implementing a C/C++ preprocessor lexer.

use super::clang::normalize_lexical;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct IncludeProbe {
    pub(crate) is_next: bool,
    pub(crate) is_quoted: bool,
    pub(crate) name: String,
    pub(crate) include_stack: Vec<PathBuf>,
}

const PROBE_TARGETS: [&str; 3] = ["__has_include", "__has_include_next", "__has_embed"];

pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

pub(crate) fn stderr_has_date_time(stderr: &[u8]) -> bool {
    contains_bytes(stderr, b"[-Wdate-time]")
}

/// Detect `#pragma clang/GCC diagnostic ignored "-Wdate-time"` or `"-Weverything"` in `-E` stdout.
pub(crate) fn stdout_has_date_time_pragma(stdout: &[u8]) -> bool {
    stdout.split(|&b| b == b'\n').any(|line| {
        let Some(r) = line.trim_ascii_start().strip_prefix(b"#").map(<[u8]>::trim_ascii_start) else { return false };
        &r[..take_ident(r, 0)] == b"pragma"
            && contains_bytes(r, b"diagnostic")
            && (contains_bytes(r, b"Wdate-time") || contains_bytes(r, b"Weverything"))
    })
}

fn is_id_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}
fn is_id(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn take_ident(b: &[u8], i: usize) -> usize {
    (i..b.len()).find(|&k| !is_id(b[k])).unwrap_or(b.len())
}
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}
fn trim_u(b: &[u8]) -> &[u8] {
    std::str::from_utf8(b).map_or_else(|_| b.trim_ascii_start(), |s| s.trim_start().as_bytes())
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

fn scan_quoted(bytes: &[u8], open: usize, reject_cmt: bool) -> Option<usize> {
    let q = *bytes.get(open)?;
    let (mut i, mut esc) = (open + 1, false);
    while let Some(&c) = bytes.get(i) {
        if c == b'\n' || (reject_cmt && !esc && c == b'/' && matches!(bytes.get(i + 1), Some(b'*' | b'/'))) {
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

fn skip_pp_num(b: &[u8], mut i: usize) -> usize {
    while let Some(&c) = b.get(i) {
        if c == b'\'' && b.get(i + 1).is_some_and(|&n| is_id(n)) {
            i += 2;
        } else if is_id(c) || c == b'.' {
            i += 1 + usize::from(matches!(c, b'e' | b'E' | b'p' | b'P') && matches!(b.get(i + 1), Some(b'+' | b'-')));
        } else {
            break;
        }
    }
    i
}

fn match_paren(b: &[u8], open: usize) -> Option<usize> {
    let (mut depth, mut i) = (0usize, open);
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                i = scan_quoted(b, i, false)?;
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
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

fn tokenize(s: &str) -> Option<Vec<Tok<'_>>> {
    let (b, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if matches!(c, b'"' | b'\'') {
            i = scan_quoted(b, i, false)?;
            out.push(Tok::Other);
        } else if b[i..].starts_with(b"##") || b[i..].starts_with(b"%:%:") {
            out.push(Tok::Paste);
            i += if c == b'#' { 2 } else { 4 };
        } else if is_id_start(c) {
            let e = take_ident(b, i + 1);
            if &s[i..e] == "__VA_OPT__" {
                let lp = skip_ws(b, e);
                if b.get(lp) == Some(&b'(') {
                    let cl = match_paren(b, lp)?;
                    out.push(Tok::VaOpt(tokenize(&s[lp + 1..cl])?));
                    i = cl + 1;
                } else {
                    out.push(Tok::VaOpt(Vec::new()));
                    i = e;
                }
            } else {
                out.push(Tok::Id(&s[i..e]));
                i = e;
            }
        } else if c.is_ascii_digit() {
            let e = skip_pp_num(b, i + 1);
            out.push(Tok::Num(&s[i..e]));
            i = e;
        } else {
            out.push(match c {
                b'(' => Tok::LP,
                b')' => Tok::RP,
                b',' => Tok::Comma,
                _ => Tok::Other,
            });
            i += s[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    Some(out)
}

fn strip_parens<'a, 'b>(mut t: &'b [Tok<'a>]) -> &'b [Tok<'a>] {
    while t.len() >= 2 && t[0] == Tok::LP && t[t.len() - 1] == Tok::RP {
        let mut d = 0usize;
        if !t.iter().enumerate().all(|(i, x)| {
            d = match x {
                Tok::LP => d + 1,
                Tok::RP => d - 1,
                _ => d,
            };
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
}

fn end_match(t: &Tok<'_>, target: &str, ps: &[&str], all: &HashSet<String>, first: bool) -> bool {
    match t {
        Tok::Id(id) => ps.contains(id) || all.contains(*id) || if first { target.starts_with(id) } else { target.ends_with(id) },
        Tok::Num(n) => {
            if first {
                target.starts_with(n)
            } else {
                target.ends_with(n)
            }
        }
        _ => true,
    }
}

fn exempt_concat(t: &[Tok<'_>], ci: usize, ps: &[&str], all: &HashSet<String>, haz: &HashSet<String>) -> bool {
    if t.get(ci + 1) != Some(&Tok::LP) {
        return false;
    }
    let (mut d, mut comma, mut n_comma) = (0usize, 0usize, 0usize);
    for (j, x) in t.iter().enumerate().skip(ci + 1) {
        match x {
            Tok::LP => d += 1,
            Tok::RP if d == 1 => {
                d = 0;
                break;
            }
            Tok::RP => d -= 1,
            Tok::Comma if d == 1 => {
                comma = j;
                n_comma += 1;
            }
            _ => {}
        }
    }
    d == 0
        && n_comma == 1
        && matches!(&t[ci + 2..comma], [Tok::Id(a0)] if !ps.contains(a0)
            && !all.contains(*a0)
            && !PROBE_TARGETS.into_iter().chain(haz.iter().map(String::as_str)).any(|s| s.starts_with(a0)))
}

fn toks_haz(t: &[Tok<'_>], name: &str, ps: &[&str], all: &HashSet<String>, pc: &HashSet<&str>, haz: &HashSet<String>) -> bool {
    let mut i = 0;
    while i < t.len() {
        match &t[i] {
            Tok::VaOpt(inner) => {
                if (i > 0 && t[i - 1] == Tok::Paste)
                    || t.get(i + 1) == Some(&Tok::Paste)
                    || toks_haz(inner, name, ps, all, pc, haz)
                {
                    return true;
                }
                i += 1;
            }
            Tok::Paste => {
                if i == 0 || i + 1 >= t.len() {
                    return true;
                }
                let (mut st, mut en) = (i - 1, i + 1);
                while t.get(en + 1) == Some(&Tok::Paste) {
                    if en + 2 >= t.len() {
                        return true;
                    }
                    en += 2;
                }
                if t[st] == Tok::Comma {
                    if en == st + 2 {
                        i = en + 1;
                        continue;
                    }
                    st += 2;
                }
                if t[st..=en].iter().any(|x| matches!(x, Tok::VaOpt(_)) || matches!(x, Tok::Id(id) if PROBE_TARGETS.contains(id)))
                    || PROBE_TARGETS
                        .into_iter()
                        .chain(haz.iter().map(String::as_str))
                        .any(|s| end_match(&t[st], s, ps, all, true) && end_match(&t[en], s, ps, all, false))
                {
                    return true;
                }
                i = en + 1;
            }
            Tok::Id(id) => {
                if PROBE_TARGETS.contains(id)
                    || (haz.contains(*id)
                        && *id != name
                        && !ps.contains(id)
                        && !(pc.contains(id) && exempt_concat(t, i, ps, all, haz)))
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

pub(crate) fn analyze_defines(dd: &str) -> DefineAnalysis {
    let (mut all_defined, mut multi, mut defs) = (HashSet::new(), HashSet::new(), Vec::new());
    for line in dd.lines() {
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
            if let Some((rp, rest_b)) = lp.split_once(')') {
                let mut v = false;
                let ps: Vec<&str> = rp
                    .split(',')
                    .filter_map(|p| match p.trim() {
                        "" => None,
                        "..." => {
                            v = true;
                            Some("__VA_ARGS__")
                        }
                        s => match s.strip_suffix("...") {
                            Some(n) => {
                                v = true;
                                Some(n.trim())
                            }
                            None => Some(s),
                        },
                    })
                    .collect();
                (Some(ps), v, Some(rest_b.trim()))
            } else {
                (Some(Vec::new()), true, None)
            }
        } else {
            (None, false, Some(tail.trim()))
        };
        defs.push((name, params, var, body.and_then(tokenize)));
    }
    let mut pc: HashSet<&str> = HashSet::new();
    while {
        let mut ch = false;
        for (name, ps, var, toks) in &defs {
            if !multi.contains(name)
                && !pc.contains(name)
                && !var
                && let (Some([p0, p1]), Some(t)) = (ps.as_deref(), toks.as_deref())
                && p0 != p1
                && (matches!(t, [Tok::Id(a), Tok::Paste, Tok::Id(b)] if a == p0 && b == p1)
                    || matches!(t, [Tok::Id(o), Tok::LP, Tok::Id(a), Tok::Comma, Tok::Id(b), Tok::RP] if pc.contains(o) && a == p0 && b == p1))
            {
                ch |= pc.insert(name);
            }
        }
        ch
    } {}
    let mut warning_wrappers = HashSet::new();
    if !all_defined.contains("__has_warning") {
        for (name, ps, var, toks) in &defs {
            if !multi.contains(name)
                && !var
                && let (Some([p0]), Some(t)) = (ps.as_deref(), toks.as_deref())
                && let [Tok::Id("__has_warning"), Tok::LP, arg @ .., Tok::RP] = strip_parens(t)
                && matches!(strip_parens(arg), [Tok::Id(a)] if a == p0)
            {
                warning_wrappers.insert((*name).to_owned());
            }
        }
    }
    let mut hazardous = HashSet::new();
    while {
        let mut ch = false;
        for (name, ps, _, toks) in &defs {
            if !hazardous.contains(*name)
                && toks.as_deref().is_none_or(|t| toks_haz(t, name, ps.as_deref().unwrap_or(&[]), &all_defined, &pc, &hazardous))
            {
                hazardous.insert((*name).to_owned());
                ch = true;
            }
        }
        ch
    } {}
    DefineAnalysis { all_defined, hazardous, warning_wrappers }
}

fn is_virt(p: &str) -> bool {
    matches!(p, "<built-in>" | "<command line>" | "<command-line>")
}
fn is_virt_path(p: &Path) -> bool {
    p.to_str().is_some_and(is_virt)
}
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || (!is_virt_path(a)
            && !is_virt_path(b)
            && matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(ca), Ok(cb)) if ca == cb))
}
fn unclosed_cmt(b: &[u8]) -> bool {
    b.windows(2).rposition(|w| w == b"/*").is_some_and(|o| !b[o + 2..].windows(2).any(|w| w == b"*/"))
}

fn parse_arg(expr: &str, open: usize, allow_angle: bool) -> Option<(bool, &str, usize)> {
    let close = match_paren(expr.as_bytes(), open)?;
    let inner = expr[open + 1..close].trim();
    let (quoted, path) = inner.strip_prefix('"').and_then(|r| r.strip_suffix('"')).map(|s| (true, s)).or_else(|| {
        allow_angle.then(|| inner.strip_prefix('<').and_then(|r| r.strip_suffix('>')).map(|s| (false, s))).flatten()
    })?;
    let safe = !path.is_empty()
        && !["\\", "\"", "\n", "\r", "\0", "/*", "//", "??", "%:"].iter().any(|p| path.contains(p))
        && (quoted || (!path.contains('<') && !path.contains('>')));
    safe.then_some((quoted, path, close))
}

fn scan_disabled_block(mut lines: &[&[u8]], stack: &[PathBuf], defs: &DefineAnalysis, probes: &mut Vec<IncludeProbe>) -> bool {
    if lines.last().is_some_and(|l| l.trim_ascii() == b"#endif") {
        lines = &lines[..lines.len() - 1];
    }
    if lines.len() >= 2 && lines[0].trim_ascii() == b"#if 0" {
        lines = &lines[1..];
    }
    let raw = lines.join(&b'\n');
    if raw.is_empty() || raw.contains(&0) {
        return false;
    }
    let (mut sp, mut i) = (Vec::with_capacity(raw.len()), 0);
    while i < raw.len() {
        if raw[i] == b'\\' {
            if raw.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            let mut j = i + 1;
            while matches!(raw.get(j), Some(b' ' | b'\t' | b'\x0b' | b'\x0c')) {
                j += 1;
            }
            if j > i + 1 && raw.get(j) == Some(&b'\n') {
                return false;
            }
        }
        sp.push(raw[i]);
        i += 1;
    }
    if contains_bytes(&sp, b"??") || contains_bytes(&sp, b"%:") {
        return false;
    }
    let (mut cl, mut i) = (Vec::with_capacity(sp.len()), 0);
    while i < sp.len() {
        let c = sp[i];
        if c.is_ascii_digit() || (c == b'.' && sp.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let e = skip_pp_num(&sp, i + 1);
            cl.extend_from_slice(&sp[i..e]);
            i = e;
        } else if matches!(c, b'"' | b'\'') {
            let Some(e) = scan_quoted(&sp, i, true) else { return false };
            cl.extend_from_slice(&sp[i..e]);
            i = e;
        } else if sp[i..].starts_with(b"/*") {
            let Some(r) = sp[i + 2..].windows(2).position(|w| w == b"*/") else { return false };
            cl.push(b' ');
            i += r + 4;
        } else if sp[i..].starts_with(b"//") {
            cl.push(b' ');
            i = sp[i + 2..].iter().position(|&b| b == b'\n').map_or(sp.len(), |r| i + 2 + r);
        } else {
            cl.push(c);
            i += 1;
        }
    }
    let Ok(text) = std::str::from_utf8(&cl) else { return false };
    let Some(ah) = text.trim_start().strip_prefix('#').map(str::trim_start) else { return false };
    let ke = take_ident(ah.as_bytes(), 0);
    if !matches!(&ah[..ke], "if" | "elif") {
        return false;
    }
    let (expr, b, mut k) = (&ah[ke..], &ah.as_bytes()[ke..], 0);
    while k < b.len() {
        let c = b[k];
        if c == b'"' {
            return false;
        } else if c.is_ascii_digit() || (c == b'.' && b.get(k + 1).is_some_and(u8::is_ascii_digit)) {
            k = skip_pp_num(b, k + 1);
        } else if c == b'\'' {
            let Some(n) = scan_quoted(b, k, false) else { return false };
            k = n;
        } else if is_id_start(c) {
            let e = take_ident(b, k + 1);
            let (id, j) = (&expr[k..e], skip_ws(b, e));
            if id == "defined" {
                let (tok, next) = if b.get(j) == Some(&b'(') {
                    let Some(cl) = match_paren(b, j) else { return false };
                    (expr[j + 1..cl].trim(), cl + 1)
                } else {
                    let ie = take_ident(b, j);
                    (&expr[j..ie], ie)
                };
                if tok.is_empty() || !is_id_start(tok.as_bytes()[0]) || !tok.bytes().all(is_id) {
                    return false;
                }
                k = next;
            } else if id == "__has_embed" {
                return false;
            } else if matches!(id, "__has_include" | "__has_include_next") {
                if defs.hazardous.contains(id) || b.get(j) != Some(&b'(') {
                    return false;
                }
                let Some((is_quoted, path, cl)) = parse_arg(expr, j, true) else { return false };
                probes.push(IncludeProbe {
                    is_next: id == "__has_include_next",
                    is_quoted,
                    name: path.to_owned(),
                    include_stack: stack.to_vec(),
                });
                k = cl + 1;
            } else if ((id == "__has_warning" && !defs.all_defined.contains("__has_warning"))
                || defs.warning_wrappers.contains(id))
                && !defs.hazardous.contains(id)
                && b.get(j) == Some(&b'(')
                && let Some((true, _, cl)) = parse_arg(expr, j, false)
            {
                k = cl + 1;
            } else if defs.hazardous.contains(id) {
                return false;
            } else {
                k = e;
            }
        } else {
            k += expr[k..].chars().next().map_or(1, char::len_utf8);
        }
    }
    true
}

/// Parse Clang `-E -dD` and `-E -frewrite-includes` output, returning `(probes, ok)` so partial
/// probes remain available as search witnesses even when `ok == false`.
pub(crate) fn scan_clang_rewrite(cwd: &Path, dd_stdout: &str, rw_stdout: &[u8]) -> (Vec<IncludeProbe>, bool) {
    let defs = analyze_defines(dd_stdout);
    let norm = normalize_newlines(rw_stdout);
    let (mut probes, mut stack, mut ok) = (Vec::new(), Vec::<PathBuf>::new(), true);
    let mut dis: Option<Vec<&[u8]>> = None;
    for line in norm.split(|&b| b == b'\n') {
        if let Some(blk) = &mut dis {
            if line == b"#if 0 /* disabled by -frewrite-includes */" {
                ok = false;
            } else if line == b"#endif /* disabled by -frewrite-includes */" {
                let real: Vec<PathBuf> = stack.iter().filter(|p| !is_virt_path(p)).cloned().collect();
                ok &= !real.is_empty() && scan_disabled_block(&std::mem::take(blk), &real, &defs, &mut probes);
                dis = None;
            } else {
                blk.push(line);
            }
        } else if line == b"#if 0 /* disabled by -frewrite-includes */" {
            dis = Some(Vec::new());
        } else if line == b"#endif /* disabled by -frewrite-includes */" {
            ok = false;
        } else if let Some(m) = line.strip_prefix(b"# ")
            && m.first().is_some_and(u8::is_ascii_digit)
        {
            let Some((file, flags)) =
                std::str::from_utf8(m).ok().and_then(|s| s.split_once('"')).and_then(|(_, r)| r.split_once('"'))
            else {
                ok = false;
                continue;
            };
            if file.contains('\\') || !flags.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_whitespace()) {
                ok = false;
                continue;
            }
            let fp = if is_virt(file) { PathBuf::from(file) } else { normalize_lexical(&cwd.join(file)) };
            match flags.split_whitespace().next() {
                Some("1") => stack.push(fp),
                Some("2") => ok &= stack.pop().is_some() && stack.last().is_some_and(|t| same_path(t, &fp)),
                _ if stack.is_empty() || (stack.len() == 1 && is_virt_path(&stack[0])) => stack = vec![fp],
                _ => ok &= same_path(stack.last().unwrap(), &fp),
            }
        } else if let Some(ah) = trim_u(line).strip_prefix(b"#").map(trim_u) {
            let ke = take_ident(ah, 0);
            let arg = trim_u(&ah[ke..]);
            ok &= match &ah[..ke] {
                b"warning" => !unclosed_cmt(ah),
                b"pragma" => {
                    !ah.trim_ascii_end().ends_with(b"\\") && (&arg[..take_ident(arg, 0)] != b"mark" || !unclosed_cmt(arg))
                }
                _ => true,
            };
        }
    }
    (probes, ok && dis.is_none() && stack.len() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzes_define_hazards_pure_concat_and_va_opt() {
        let safe_dd = "\
#define BUILDFLAG_CAT_INDIRECT(a, b) a ## b
#define BUILDFLAG_CAT(a, b) BUILDFLAG_CAT_INDIRECT(a, b)
#define BUILDFLAG(flag) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, flag)())
#define UPRV_HAS_WARNING(x) __has_warning(x)
#define SK_ABORT(fmt, ...) abort(fmt, ##__VA_ARGS__)
#define BASE_IS_EMPTY(...) BASE_INTERNAL_IS_##__VA_OPT__(NON_)##EMPTY
#define INT64_C(v) (v ## LL)
";
        let defs = analyze_defines(safe_dd);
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
        let bad = analyze_defines(bad_dd);
        for h in ["CAT", "CHECK", "Y", "F", "BUILDFLAG_INTERNAL_X", "BUILDFLAG"] {
            assert!(bad.hazardous.contains(h), "expected {h} in hazardous: {:?}", bad.hazardous);
        }
        assert!(!bad.warning_wrappers.contains("MULTI_W"));
    }

    #[test]
    fn scans_rewrite_blocks_stacks_sentinels_and_desync_guards() {
        let cwd = Path::new("/repo/out");
        let dd = "#define UPRV_HAS_WARNING(x) __has_warning(x)\n#define H __has_include(\"x.h\")\n";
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
        let (probes, ok) = scan_clang_rewrite(cwd, dd, rw);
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
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_\\ \t\ninclude(<x.h>)\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if __has_embed(\"x\")\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#pragma mark - see src/*.h\n",
            b"# 1 \"main.cc\"\n#warning see src/*.h\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if \"a/*b\"\n#endif\n#endif /* disabled by -frewrite-includes */\n",
            b"# 1 \"main.cc\"\n#if 0 /* disabled by -frewrite-includes */\n#if ??=\n#endif\n#endif /* disabled by -frewrite-includes */\n",
        ] {
            assert!(!scan_clang_rewrite(cwd, dd, bad_rw).1, "expected reject for {:?}", String::from_utf8_lossy(bad_rw));
        }

        assert!(stderr_has_date_time(b"a.cc:1:1: warning: ... [-Wdate-time]\n"));
        assert!(stdout_has_date_time_pragma(b"#pragma clang diagnostic ignored \"-Wdate-time\"\n"));
        assert!(stdout_has_date_time_pragma(b"#pragma GCC diagnostic ignored \"-Weverything\"\n"));
        assert!(!stdout_has_date_time_pragma(b"#pragma clang diagnostic ignored \"-Wunused\"\n"));
    }
}
