//! Fail-closed C/C++ preprocessor probe scanner for Direct Mode (`layr-cc`).
//!
//! Normalizes line endings, splices `\` + horizontal/vertical whitespace + `\n` outside C++11
//! raw strings, strips C++14 digit separators and phase-3 comments onto single spaces, skips
//! non-conditional directives without opening `'`, extracts literal `__has_include` /
//! `__has_include_next` queries, tracks TU-wide paste macro propagation, and fails closed
//! (`None`) on any ambiguous construct.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
pub(crate) struct IncludeProbe {
    pub(crate) is_next: bool,
    pub(crate) is_quoted: bool,
    pub(crate) name: String,
}

const HAZARD_QUERIES: [&str; 6] = ["__has_include", "__has_include_next", "__has_embed", "__TIME__", "__DATE__", "__TIMESTAMP__"];
const SAFE_QUERIES: [&str; 23] = [
    "__has_warning",
    "__has_feature",
    "__has_extension",
    "__has_builtin",
    "__has_attribute",
    "__has_cpp_attribute",
    "__has_c_attribute",
    "__has_declspec_attribute",
    "__has_ptrcheck",
    "__has_safe_buffers",
    "__has_keyword",
    "__has_constexpr_builtin",
    "__has_identifier",
    "__has_target_feature",
    "__has_unique_object_representations",
    "__has_virtual_destructor",
    "__has_trivial_constructor",
    "__has_trivial_copy",
    "__has_trivial_assign",
    "__has_trivial_destructor",
    "__has_nothrow_constructor",
    "__has_nothrow_copy",
    "__has_nothrow_assign",
];

fn is_id(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_id_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_suspicious_has(id: &str) -> bool {
    id == "__has" || ["__has_", "_has_include", "_has_embed", "has_include", "has_embed"].iter().any(|p| id.starts_with(p))
}

/// Phase-2 cursor that transparently skips `\` + `[ \t\x0b\x0c]*` + `\n`.
#[derive(Clone, Copy)]
struct Cur<'a>(&'a [u8], usize);

impl Cur<'_> {
    fn peek(&mut self) -> Option<u8> {
        while let Some(&b) = self.0.get(self.1) {
            if b == b'\\' {
                let mut j = self.1 + 1;
                while matches!(self.0.get(j), Some(b' ' | b'\t' | b'\x0b' | b'\x0c')) {
                    j += 1;
                }
                if self.0.get(j) == Some(&b'\n') {
                    self.1 = j + 1;
                    continue;
                }
            }
            return Some(b);
        }
        None
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.1 += 1;
        Some(b)
    }

    fn try_skip_block(&mut self, single_line: bool) -> Option<bool> {
        let mut p = *self;
        if p.next() != Some(b'/') || p.next() != Some(b'*') {
            return Some(false);
        }
        while let Some(b) = p.next() {
            if single_line && b == b'\n' {
                return None;
            }
            if b == b'*' && p.peek() == Some(b'/') {
                p.next();
                *self = p;
                return Some(true);
            }
        }
        None
    }

    fn skip_quoted(&mut self, q: u8, mut out: Option<&mut Vec<u8>>) {
        let mut esc = false;
        while let Some(b) = self.peek().filter(|&b| b != b'\n') {
            self.next();
            if let Some(buf) = out.as_deref_mut() {
                buf.push(b);
            }
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == q {
                break;
            }
        }
    }
}

fn skip_quoted(bytes: &[u8], i: usize) -> usize {
    let mut c = Cur(bytes, i + 1);
    c.skip_quoted(bytes[i], None);
    c.1
}

fn take_ident(bytes: &[u8], i: usize) -> usize {
    (i..bytes.len()).find(|&x| !is_id(bytes[x])).unwrap_or(bytes.len())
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

pub(crate) fn contains_time_macro(bytes: &[u8]) -> bool {
    let lf = normalize_newlines(bytes);
    let mut c = Cur(&lf, 0);
    while let Some(b) = c.next() {
        if b == b'_'
            && HAZARD_QUERIES[3..].iter().any(|h| {
                let mut p = c;
                h.as_bytes()[1..].iter().all(|&w| p.next() == Some(w))
            })
        {
            return true;
        }
    }
    false
}

fn try_skip_raw(bytes: &[u8], start: usize, allow_raw_strings: bool) -> Option<Option<usize>> {
    let Some(paren) = (start..bytes.len().min(start + 17))
        .find(|&j| !bytes[j].is_ascii() || b" ()\\\t\x0b\x0c\n\r".contains(&bytes[j]))
        .filter(|&p| bytes[p] == b'(')
    else {
        return Some(None);
    };
    if !allow_raw_strings {
        return None;
    }
    let pat = [b")".as_slice(), &bytes[start..paren], b"\""].concat();
    bytes[paren + 1..].windows(pat.len()).position(|w| w == pat).map(|e| Some(paren + 1 + e + pat.len()))
}

fn normalize_source(bytes: &[u8], allow_raw_strings: bool) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let text = String::from_utf8_lossy(bytes);
    let lf = normalize_newlines(text.as_bytes());
    let mut c = Cur(&lf, 0);
    let mut out = Vec::with_capacity(lf.len());
    // 0 = mid-line, 1 = line start, 2 = after `#`, 3 = raw directive, 4 = raw directive after quote.
    let mut st = 1u8;
    while let Some(b) = c.peek() {
        if st <= 3 && c.try_skip_block(st == 3)? {
            out.push(b' ');
            continue;
        }
        c.next();
        match b {
            b'\n' => {
                out.push(b);
                st = 1;
            }
            b'?' if {
                let mut p = c;
                p.next() == Some(b'?') && p.next().is_some_and(|n| b"=/'()!<>-".contains(&n))
            } =>
            {
                return None;
            }
            b'/' if st <= 3 && c.peek() == Some(b'/') => {
                while c.peek().is_some_and(|n| n != b'\n') {
                    c.next();
                }
            }
            b'"' | b'\'' if st == 3 => st = 4,
            b'/' if st == 4 && c.peek() == Some(b'*') => return None,
            _ if st >= 3 => {}
            b' ' | b'\t' | b'\x0b' | b'\x0c' => out.push(b' '),
            b'#' if st == 1 => {
                out.push(b);
                st = 2;
            }
            b'%' if st == 1 && c.peek() == Some(b':') => return None,
            b'"' | b'\'' => {
                st = 0;
                out.push(b);
                c.skip_quoted(b, Some(&mut out));
            }
            _ if is_id_start(b) => {
                let start = out.len();
                out.push(b);
                while c.peek().is_some_and(is_id) {
                    out.push(c.next()?);
                }
                if st == 2 {
                    st = match &out[start..] {
                        b"line" => return None,
                        b"pragma" | b"error" | b"warning" | b"ident" => 3,
                        _ => 0,
                    };
                } else {
                    st = 0;
                    if matches!(&out[start..], b"R" | b"u8R" | b"uR" | b"UR" | b"LR")
                        && c.peek() == Some(b'"')
                        && let Some(end) = try_skip_raw(c.0, c.1 + 1, allow_raw_strings)?
                    {
                        out.truncate(start);
                        out.extend_from_slice(b"\"\"");
                        c.1 = end;
                    }
                }
            }
            _ if b.is_ascii_digit() || (b == b'.' && c.peek().is_some_and(|n| n.is_ascii_digit())) => {
                if st == 2 && b.is_ascii_digit() {
                    return None;
                }
                st = 0;
                out.push(b);
                while let Some(nb) = c.peek() {
                    if nb == b'\'' {
                        let mut p = c;
                        p.next();
                        if p.peek().is_some_and(is_id) {
                            out.push(p.next()?);
                            c = p;
                        } else {
                            break;
                        }
                    } else if is_id(nb) || nb == b'.' {
                        out.push(c.next()?);
                        if b"eEpP".contains(&nb) && matches!(c.peek(), Some(b'+' | b'-')) {
                            out.push(c.next()?);
                        }
                    } else {
                        break;
                    }
                }
            }
            _ => {
                st = 0;
                out.push(b);
            }
        }
    }
    String::from_utf8(out).ok()
}

fn chain_matches_hazard(chain: &[(&str, bool)], h: &str) -> bool {
    if chain.iter().all(|&(_, f)| f) {
        return chain.iter().map(|&(t, _)| t).collect::<String>() == h;
    }
    let mut cur = 0;
    for (i, &(t, f)) in chain.iter().enumerate() {
        if !f {
            continue;
        }
        if i == 0 && !h.starts_with(t) {
            return false;
        }
        if i + 1 == chain.len() {
            return h[cur..].ends_with(t);
        }
        let Some(rel) = h[cur..].find(t) else { return false };
        cur += rel + t.len();
    }
    true
}

fn inspect_pastes(body: &str, params: &[&str]) -> Option<bool> {
    let bytes = body.as_bytes();
    let fixed = |t: &str| !t.is_empty() && !params.contains(&t);
    let (mut i, mut generic) = (0, false);
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'') {
            i = skip_quoted(bytes, i);
        } else if body[i..].starts_with("##") {
            let stop = bytes[..i].iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |p| p + 1);
            let start = bytes[..stop].iter().rposition(|&b| !is_id(b)).map_or(0, |p| p + 1);
            let left = &body[start..stop];
            let mut saw_va_opt = stop > 0 && bytes[stop - 1] == b')';
            let mut chain = vec![(left, fixed(left))];
            while body[i..].starts_with("##") {
                let j = skip_ws(bytes, i + 2);
                let mut k = take_ident(bytes, j);
                let tok = &body[j..k];
                if tok == "__VA_OPT__" {
                    saw_va_opt = true;
                    chain.push(("", false));
                    let lp = skip_ws(bytes, k);
                    if bytes.get(lp) == Some(&b'(') {
                        k = find_matching_paren(body, lp)? + 1;
                    }
                } else {
                    chain.push((tok, fixed(tok)));
                }
                i = skip_ws(bytes, k);
            }
            if HAZARD_QUERIES.iter().any(|h| chain_matches_hazard(&chain, h)) {
                if saw_va_opt || chain.iter().any(|&(t, f)| f && !t.bytes().all(|b| b == b'_')) {
                    return None;
                }
                generic |= !left.is_empty();
            }
        } else {
            i += 1;
        }
    }
    Some(generic)
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let (bytes, mut depth, mut i) = (s.as_bytes(), 0, open_idx);
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_quoted(bytes, i);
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

fn parse_header_arg(raw: &str) -> Option<(bool, String)> {
    let t = raw.trim();
    let (q, inner, bad) = match (t.as_bytes().first(), t.as_bytes().last()) {
        (Some(b'<'), Some(b'>')) if t.len() > 2 => (false, &t[1..t.len() - 1], "<>\"\n\r\u{FFFD}"),
        (Some(b'"'), Some(b'"')) if t.len() > 2 => (true, &t[1..t.len() - 1], "\"\n\r\u{FFFD}"),
        _ => return None,
    };
    (!inner.chars().any(|c| bad.contains(c))).then(|| (q, inner.into()))
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

#[derive(Default)]
pub(crate) struct TuScan {
    paste_macros: HashSet<String>,
    prop_edges: HashMap<String, Vec<String>>,
    if_idents: HashSet<String>,
}

/// Shared scanner for `#define` bodies and `#if` / `#elif` expressions.
fn scan_expr(
    expr: &str,
    def: Option<(&str, &[&str])>,
    probes: &mut Vec<IncludeProbe>,
    wrappers: &HashSet<String>,
    tu: &mut TuScan,
) -> Option<()> {
    let is_define = def.is_some();
    let bytes = expr.as_bytes();
    let arg_empty = |l, r| expr[l + 1..r].trim().is_empty();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if is_define && matches!(b, b'"' | b'\'') {
            i = skip_quoted(bytes, i);
        } else if (!is_define && b == b'"') || (b == b'(' && bytes.get(skip_ws(bytes, i + 1)) == Some(&b'<')) {
            return None;
        } else if !is_define && b == b')' {
            let next = skip_ws(bytes, i + 1);
            if bytes.get(next) == Some(&b'(') && !arg_empty(next, find_matching_paren(expr, next)?) {
                return None;
            }
            i += 1;
        } else if is_id_start(b) {
            let end = take_ident(bytes, i + 1);
            let id = &expr[i..end];
            i = end;
            let j = skip_ws(bytes, i);
            if id == "defined" {
                let (tok, next) = if bytes.get(j) == Some(&b'(') {
                    let c = find_matching_paren(expr, j)?;
                    (expr[j + 1..c].trim(), c + 1)
                } else {
                    let k = take_ident(bytes, j);
                    (&expr[j..k], k)
                };
                if !tok.is_empty() && tok.bytes().all(is_id) {
                    i = next;
                    continue;
                }
            }
            if matches!(id, "__has_include" | "__has_include_next") && (!is_define || id == "__has_include") {
                if bytes.get(j) != Some(&b'(') {
                    return None;
                }
                let close = find_matching_paren(expr, j)?;
                let (is_quoted, name) = parse_header_arg(&expr[j + 1..close])?;
                if is_define && is_quoted {
                    return None;
                }
                probes.push(IncludeProbe { is_next: id == "__has_include_next", is_quoted, name });
                i = close + 1;
            } else if SAFE_QUERIES.contains(&id) || wrappers.contains(id) {
                if bytes.get(j) == Some(&b'(') {
                    let close = find_matching_paren(expr, j)?;
                    if !SAFE_QUERIES.contains(&id) {
                        let a = expr[j + 1..close].trim();
                        if a.len() < 2 || !a.starts_with('"') || !a.ends_with('"') || skip_quoted(a.as_bytes(), 0) != a.len() {
                            return None;
                        }
                    }
                    i = close + 1;
                }
            } else if is_suspicious_has(id) || (!is_define && (id.contains("__has_include") || id.contains("__has_embed"))) {
                return None;
            } else if let Some((def_name, params)) = def {
                let skip = id == def_name
                    || params.contains(&id)
                    || (bytes.get(j) == Some(&b'(')
                        && find_matching_paren(expr, j).is_some_and(|c1| {
                            let k = skip_ws(bytes, c1 + 1);
                            bytes.get(k) == Some(&b'(') && find_matching_paren(expr, k).is_some_and(|c2| arg_empty(k, c2))
                        }));
                if !skip {
                    tu.prop_edges.entry(id.into()).or_default().push(def_name.into());
                }
            } else {
                tu.if_idents.insert(id.to_string());
            }
        } else {
            i += 1;
        }
    }
    Some(())
}

fn scan_define(
    after_kw: &str,
    in_else: bool,
    probes: &mut Vec<IncludeProbe>,
    wrappers: &mut HashSet<String>,
    tu: &mut TuScan,
) -> Option<()> {
    let s = after_kw.trim_start();
    let name_end = take_ident(s.as_bytes(), 0);
    if name_end == 0 {
        return None;
    }
    let name = &s[..name_end];
    let tail = &s[name_end..];
    let (params, body) = if let Some(after_lp) = tail.strip_prefix('(') {
        let (raw_p, rest) = after_lp.split_once(')')?;
        let ps = raw_p
            .split(',')
            .map(|r| match r.trim() {
                "..." => "__VA_ARGS__",
                t => t.strip_suffix("...").map_or(t, str::trim),
            })
            .filter(|p| !p.is_empty())
            .collect();
        (ps, rest.trim())
    } else {
        (Vec::new(), tail.trim())
    };
    if matches!(name, "__has_include" | "__has_include_next") && matches!(body, "0" | "(0)") {
        return Some(());
    }
    if body.contains("%:%:") {
        return None;
    }
    if inspect_pastes(body, &params)? {
        tu.paste_macros.insert(name.to_string());
    }
    scan_expr(body, Some((name, &params)), probes, wrappers, tu)?;
    fn unwrap_parens(mut s: &str) -> &str {
        while s.starts_with('(') && find_matching_paren(s, 0) == Some(s.len() - 1) {
            s = s[1..s.len() - 1].trim();
        }
        s
    }
    if params.len() == 1
        && unwrap_parens(body)
            .strip_prefix("__has_warning")
            .map(str::trim_start)
            .is_some_and(|a| a.starts_with('(') && unwrap_parens(a) == params[0])
    {
        if in_else {
            return None;
        }
        wrappers.insert(name.to_string());
    } else if !matches!(body, "0" | "(0)") {
        wrappers.remove(name);
    }
    Some(())
}

fn any_ident(s: &str, mut pred: impl FnMut(&str) -> bool) -> bool {
    let (b, mut i) = (s.as_bytes(), 0);
    while i < b.len() {
        if is_id_start(b[i]) && (i == 0 || !is_id(b[i - 1])) {
            let end = take_ident(b, i + 1);
            if pred(&s[i..end]) {
                return true;
            }
            i = end;
        } else {
            i += 1;
        }
    }
    false
}

impl TuScan {
    /// Scan a source or header buffer for Direct Mode soundness and extract literal
    /// `__has_include` / `__has_include_next` probes. Returns `None` if preprocessing is required.
    pub(crate) fn scan_file(&mut self, bytes: &[u8], allow_raw_strings: bool) -> Option<Vec<IncludeProbe>> {
        let clean = normalize_source(bytes, allow_raw_strings)?;
        if any_ident(&clean, |id| id == "__has_embed") {
            return None;
        }
        let (mut probes, mut wrappers, mut cond_stack) = (Vec::new(), HashSet::new(), Vec::new());
        for raw_line in clean.lines() {
            let trimmed = raw_line.trim_start();
            let Some(rest) = trimmed.strip_prefix('#').map(str::trim_start) else {
                if trimmed.contains("%:%:") {
                    return None;
                }
                continue;
            };
            let end = take_ident(rest.as_bytes(), 0);
            let (kw, arg) = (&rest[..end], &rest[end..]);
            match kw {
                "define" => scan_define(arg, cond_stack.contains(&true), &mut probes, &mut wrappers, self)?,
                "undef" => {
                    wrappers.remove(arg.trim());
                }
                "if" => {
                    cond_stack.push(false);
                    scan_expr(arg, None, &mut probes, &wrappers, self)?;
                }
                "ifdef" | "ifndef" => cond_stack.push(false),
                "elif" | "else" | "elifdef" | "elifndef" => {
                    if let Some(t) = cond_stack.last_mut() {
                        *t = true;
                    } else {
                        cond_stack.push(true);
                    }
                    if kw == "elif" {
                        scan_expr(arg, None, &mut probes, &wrappers, self)?;
                    }
                }
                "endif" => {
                    cond_stack.pop();
                }
                _ => {}
            }
        }
        Some(probes)
    }

    pub(crate) fn finish(&mut self) -> bool {
        let mut work: Vec<String> = self.paste_macros.iter().cloned().collect();
        while let Some(id) = work.pop() {
            if self.if_idents.contains(&id) {
                return false;
            }
            for next in self.prop_edges.get(&id).into_iter().flatten() {
                if self.paste_macros.insert(next.clone()) {
                    work.push(next.clone());
                }
            }
        }
        true
    }
}

#[cfg(test)]
fn scan_include_probes(bytes: &[u8]) -> Option<Vec<IncludeProbe>> {
    let mut tu = TuScan::default();
    let probes = tu.scan_file(bytes, true)?;
    tu.finish().then_some(probes)
}

#[cfg(test)]
fn scan_include_probes_c(bytes: &[u8]) -> Option<Vec<IncludeProbe>> {
    let mut tu = TuScan::default();
    let probes = tu.scan_file(bytes, false)?;
    tu.finish().then_some(probes)
}

/// True when a `-D` macro value contains a suspicious `__has_*` / `has_include` / `has_embed`
/// token, or assigns `__TIME__` / `__DATE__` / `__TIMESTAMP__` on the RHS of `=`.
pub(crate) fn suspicious_define_value(val: &str) -> bool {
    any_ident(val, |id| !SAFE_QUERIES.contains(&id) && is_suspicious_has(id))
        || val.split_once('=').is_some_and(|(_, rhs)| any_ident(rhs, |id| HAZARD_QUERIES[3..].contains(&id)))
}

/// Conservative check for compiler command-line arguments (such as `-D...` or `-include ...`).
pub(crate) fn hidden_probe_arg(text: &str) -> bool {
    ["__has_embed", "__has_include", "##", "%:", "??"].iter().any(|p| text.contains(p))
        || text.contains(['\r', '\n'])
        || text.split('#').skip(1).any(|r| {
            let c = r.trim_start();
            c.starts_with("line") || c.starts_with(|ch: char| matches!(ch, '/' | '\\') || ch.is_ascii_digit())
        })
        || text
            .trim_end()
            .strip_suffix('\\')
            .is_some_and(|p| p.ends_with(|c: char| c.is_ascii_alphanumeric() || "_#%:".contains(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_hidden_probes_and_macro_pasting_in_ifs() {
        for query in [
            "__has_embed(\"data\")",
            "#if __has_embed(\"data\")\n#endif",
            "#if __has_\\\ninclude(MACRO)\n#endif",
            "#if __has_\\\r\ninclude(MACRO)\n#endif",
            "#if __has_\\   \t\ninclude(MACRO)\n#endif",
            "#define P(x) __has_ ## x",
            "#define P(...) __has_##__VA_ARGS__",
            "#define CAT(a, ...) a ## __VA_ARGS__\n#if CAT(X, Y)\n#endif",
            "#define PROBE(a,b) a ## b\n#if PROBE(__has_,include)(<Foo/Opt.h>)\n#endif",
            "#define CAT(a,b) a ## b\n#define CHECK CAT(__has_, include)",
            "#define CAT(a,b) a ## b\n#define A __h\n#define B as_include\n#define M(x,y) CAT(x,y)\n#if M(A,B)(<Foo/Opt.h>)\n#endif",
            "#define CAT(a,b) a ## b\n#if CAT(X,Y)(F)\n#endif",
            "#if __has_include(MACRO)\n#endif",
            "??=??=",
            "# 18 \"query.c\" 1",
            "#line 18",
            "#line 18 \"Don't.h\"",
            "#/**/ 18",
            "const char *s = R\"(unterminated\";",
            "/* unterminated comment",
        ] {
            assert!(scan_include_probes(query.as_bytes()).is_none(), "expected None for {query:?}");
        }
    }

    #[test]
    fn accepts_real_sdk_comments_concat_macros_and_literal_probes() {
        let sample = b"\
/* [???] process and group IDs */
#define _LIBCPP_CONCAT_IMPL(_X, _Y) _X##_Y
#define INT64_C(v) (v ## LL)
#define LOG(fmt, ...) printf(fmt, ##__VA_ARGS__)
#define BUILDFLAG_CAT_INDIRECT(a, b) a ## b
#define BUILDFLAG_CAT(a, b) BUILDFLAG_CAT_INDIRECT(a, b)
#define BUILDFLAG(flag) (BUILDFLAG_CAT(BUILDFLAG_INTERNAL_, flag)())
#ifndef __has_include
#define __has_include(x) 0
#endif
#if BUILDFLAG(IS_APPLE) && __has_include(<stdint.h>)
#endif /* !__has_include(<ptrcheck.h>) */
#if defined(__has_include) && __has_include(\"opt.h\")
#elif __has_include_next(<float.h>)
#endif
#if __has_warning(\"-Winvalid-specialization\")
#endif
#error \"the __has_include check should move\"
#define VALUE \\\n42
";
        let probes = scan_include_probes(sample).expect("sample should be analyzable");
        assert_eq!(
            probes,
            vec![
                IncludeProbe { is_next: false, is_quoted: false, name: "stdint.h".into() },
                IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() },
                IncludeProbe { is_next: true, is_quoted: false, name: "float.h".into() },
            ]
        );
        assert_eq!(
            scan_include_probes(b"#if __has_\\\ninclude(<x.h>)\n#endif"),
            Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "x.h".into() }])
        );
        assert_eq!(scan_include_probes(b"#define INT64_C(v) (v ## LL)\n#if INT64_C(1) > 0\n#endif"), Some(vec![]));
        assert_eq!(
            scan_include_probes(b"#if __has_\\  \t\ninclude(<x.h>)\n#endif"),
            Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "x.h".into() }])
        );
    }

    #[test]
    fn handles_lexer_edge_cases_for_line_endings_numbers_raw_strings_and_directives() {
        let cases: &[(&[u8], Vec<IncludeProbe>)] = &[
            (b"#if __has_include(<a.h>)\r#endif\r", vec![IncludeProbe { is_next: false, is_quoted: false, name: "a.h".into() }]),
            (
                b"#if __has_include(<a.h>)\r\n#endif\r\n",
                vec![IncludeProbe { is_next: false, is_quoted: false, name: "a.h".into() }],
            ),
            (
                b"int x = 10'000; int y = 0xFF'AA; int z = 0b10'10; // don't touch\n#if 10'000 && __has_include(\"opt.h\")\n#endif\n",
                vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }],
            ),
            (
                b"const char *s = R\"(a\"b /* not a comment)\";\nconst char8_t *t = u8R\"d(\\\n\"/*)d\";\n#if __has_include(\"opt.h\")\n#endif\n",
                vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }],
            ),
            (
                b"const char *unclosed = 'x\n#if __has_include(\"opt.h\")\n#endif\n",
                vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }],
            ),
            (
                b"#pragma mark Don't\n#warning Don't\n#error Don't\n#ident \"Don't\"\n#if __has_include(\"opt.h\")\n#endif\n",
                vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }],
            ),
            (
                b"#if /* line1\nline2 */ __has_include(<opt.h>)\n#elif /* a\nb */ !__has_include(<opt2.h>)\n#endif\n",
                vec![
                    IncludeProbe { is_next: false, is_quoted: false, name: "opt.h".into() },
                    IncludeProbe { is_next: false, is_quoted: false, name: "opt2.h".into() },
                ],
            ),
            (
                b"#if!__has_include(<opt.h>)\n#elif(__has_include(<opt2.h>))\n#endif\n",
                vec![
                    IncludeProbe { is_next: false, is_quoted: false, name: "opt.h".into() },
                    IncludeProbe { is_next: false, is_quoted: false, name: "opt2.h".into() },
                ],
            ),
        ];
        for (src, want) in cases {
            assert_eq!(scan_include_probes(src), Some(want.clone()), "case {:?}", String::from_utf8_lossy(src));
        }
        assert!(suspicious_define_value("CAT(__has_,include)"));
        assert!(suspicious_define_value("__has_include(<x.h>)"));
        assert!(!suspicious_define_value("__DATE__="));
        assert!(!suspicious_define_value("_LIBCPP_CONSTINIT=constinit"));
    }

    #[test]
    fn accepts_apple_sdk_queries_literal_define_probes_and_warning_wrappers() {
        let queries = b"\
#if defined(__has_ptrcheck) && __has_ptrcheck
#endif
#if __has_safe_buffers
#endif
#if __has_keyword(__is_final)
#endif
#define SEC_HAS_LIBDER __has_include(<libDER/libDER.h>)
#define UPRV_HAS_WARNING(x) __has_warning(x)
#if UPRV_HAS_WARNING(\"-Wimplicit-fallthrough\")
#endif
";
        let probes = scan_include_probes(queries).expect("SDK queries should be accepted");
        assert_eq!(probes, vec![IncludeProbe { is_next: false, is_quoted: false, name: "libDER/libDER.h".into() }]);

        for rejected in [
            "#define BAD_QUOTED __has_include(\"local.h\")",
            "#define BAD_NEXT __has_include_next(<x.h>)",
            "#define BAD_PARAM(x) __has_include(x)",
            "#if UNKNOWN_WRAP(\"-Wimplicit-fallthrough\")\n#endif",
            "#if __has_unknown_query(1)\n#endif",
        ] {
            assert!(scan_include_probes(rejected.as_bytes()).is_none(), "expected None for {rejected:?}");
        }
    }

    #[test]
    fn handles_macroman_comments_warning_fallback_and_paste_chains() {
        assert_eq!(
            scan_include_probes(b"/* CA\x92s key */\n#if __has_include(<stdint.h>)\n#endif"),
            Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "stdint.h".into() }])
        );
        assert!(scan_include_probes(b"#if __has_include(\"bad\x92.h\")\n#endif").is_none());

        let fallback = b"\
#ifdef __has_warning
#define UPRV_HAS_WARNING(x) __has_warning(x)
#else
#define UPRV_HAS_WARNING(x) 0
#endif
#if UPRV_HAS_WARNING(\"-Wimplicit-fallthrough\")
#endif
#define ABSL_INTERNAL_C_SYMBOL_HELPER_2(x, v) x##_##v
#define FRIEND_TEST(test_case_name, test_name) friend class test_case_name##_##test_name##_Test
#define XPC_DECL(name) typedef struct _##name##_s * name##_t
#define EXPORT_TEMPLATE_INVOKE_2(which, style, e) EXPORT_TEMPLATE_##which##_##style(e)
#define ABSL_LOG(severity) ABSL_LOG_INTERNAL_LOG_IMPL(_##severity)
#define OS_WORKGROUP_SUBCLASS_DECL_PROTO(name, swift_name, ...) OS_SWIFT_NAME(swift_name) OS_OBJECT_DECL_PROTOCOL(name ## __VA_ARGS__)
";
        assert_eq!(scan_include_probes(fallback), Some(vec![]));

        for rejected in [
            "#define P(x) __has_ ## x",
            "#define Q(x) x ## _include",
            "#define C(a,b) a##_##b\n#if C(__has, include)(<x.h>)\n#endif",
            "#define D(x) _##x\n#if D(_has_include)(<x.h>)\n#endif",
        ] {
            assert!(scan_include_probes(rejected.as_bytes()).is_none(), "expected None for {rejected:?}");
        }
    }

    #[test]
    fn round2_scanner_and_time_macro_regressions() {
        // P0-1: `/*` inside `#pragma`, `#warning`, `#error`, `#ident` must fail closed.
        for raw_dir in [
            "#pragma mark - see src/*.h\n#if __has_include(\"opt.h\")\n#endif\n/* end */",
            "#warning see src/*.h\n#if __has_include(\"opt.h\")\n#endif\n/* end */",
            "#error see src/*.h\n#if __has_include(\"opt.h\")\n#endif\n/* end */",
            "#ident \"src/*.h\"\n#if __has_include(\"opt.h\")\n#endif\n/* end */",
            "#error \"http://a\" /*\n#if __has_include(\"opt.h\")\n#endif\n*/",
            "#pragma pack(1) /* multi\nline */\n#if __has_include(\"opt.h\")\n#endif\n",
            "#pragma mark Don't /* c */\n#if __has_include(\"opt.h\")\n#endif\n",
            "#error \"http://a/*b\"\n#if __has_include(\"opt.h\")\n#endif\n",
        ] {
            assert!(scan_include_probes(raw_dir.as_bytes()).is_none(), "expected None for {raw_dir:?}");
        }
        for sdk_pragma in [
            "#pragma pack(1)    /* push packing of 1 byte */\n#if __has_include(\"opt.h\")\n#endif\n",
            "#pragma once // see src/*.h\n#if __has_include(\"opt.h\")\n#endif\n",
        ] {
            assert_eq!(
                scan_include_probes(sdk_pragma.as_bytes()),
                Some(vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }]),
                "expected probe for {sdk_pragma:?}"
            );
        }

        // P0-2: Leading UTF-8 BOM must be stripped before line-1 directives.
        assert_eq!(
            scan_include_probes(b"\xEF\xBB\xBF#if __has_include(\"opt.h\")\n#endif\n"),
            Some(vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }])
        );

        // P3-8: FF/VT splices, `\n\r` newlines, and `#\x0c`.
        for src in [
            b"#if __has_\\\x0c\ninclude(<x.h>)\n#endif\n".as_slice(),
            b"#if __has_\\\x0b\ninclude(<x.h>)\n#endif\n",
            b"#if __has_\\\n\rinclude(<x.h>)\n#endif\n",
            b"#\x0cif __has_include(<x.h>)\n#endif\n",
        ] {
            assert_eq!(
                scan_include_probes(src),
                Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "x.h".into() }]),
                "splice case {src:?}"
            );
        }

        // P3-8: NUL bytes fail closed.
        assert!(scan_include_probes(b"#\0if __has_include(<x.h>)\n#endif\n").is_none());

        // P3-8: `R"(` fails closed in C mode, allowed in C++ mode.
        let raw_c = b"const char *s = R\"(a\"b /* not comment)\";\n#if __has_include(\"opt.h\")\n#endif\n";
        assert!(scan_include_probes_c(raw_c).is_none());
        assert_eq!(
            scan_include_probes(raw_c),
            Some(vec![IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() }])
        );

        // P3-8: warning wrapper in `#else` / `#elif` or misused with non-string arg fails closed.
        for bad_wrap in [
            "#if 1\n#define W(x) x\n#else\n#define W(x) __has_warning(x)\n#endif\n#if W(__has_include(\"opt.h\"))\n#endif\n",
            "#if 1\n#define W(x) x\n#elif 1\n#define W(x) __has_warning(x)\n#endif\n#if W(__has_include(\"opt.h\"))\n#endif\n",
            "#if 0\n#define W(x) __has_warning(x)\n#endif\n#if W(__has_include(\"opt.h\"))\n#endif\n",
        ] {
            assert!(scan_include_probes(bad_wrap.as_bytes()).is_none(), "expected None for {bad_wrap:?}");
        }

        // P3-8: `__VA_OPT__` adjacent to `##` fails closed; Blink BASE_IS_EMPTY stays allowed.
        assert!(scan_include_probes(b"#define M(...) __h##__VA_OPT__(as_include)\n#if M(1)(<x.h>)\n#endif\n").is_none());
        assert!(scan_include_probes(b"#define M(...) __VA_OPT__(__has_)##include\n#if M(1)(<x.h>)\n#endif\n").is_none());
        assert_eq!(
            scan_include_probes(
                b"#define BASE_IS_EMPTY(...) BASE_INTERNAL_IS_##__VA_OPT__(NON_)##EMPTY\n#define BASE_INTERNAL_IS_EMPTY 1\n"
            ),
            Some(vec![])
        );

        // P3-8: Multi-step alias and cross-header propagation (both forward and reverse order);
        // real Chromium/macOS SDK macros remain allowed.
        let two_step = b"#define CAT(a,b) a##b\n#define X CAT(__h, as_include)\n#define Y X(\"opt.h\")\n#if Y\n#endif\n";
        assert!(scan_include_probes(two_step).is_none());
        let h_cat = b"#define CAT(a,b) a##b\n";
        let h_use = b"#define X CAT(__h, as_include)\n#define Y X(\"opt.h\")\n#if Y\n#endif\n";
        let mut tu_fwd = TuScan::default();
        assert!(tu_fwd.scan_file(h_cat, true).is_some());
        assert!(tu_fwd.scan_file(h_use, true).is_some());
        assert!(!tu_fwd.finish());
        let mut tu_rev = TuScan::default();
        assert!(tu_rev.scan_file(h_use, true).is_some());
        assert!(tu_rev.scan_file(h_cat, true).is_some());
        assert!(!tu_rev.finish());
        assert_eq!(scan_include_probes(b"#define PA_WINDOWS_HANDLE_TYPE(name) name##__,\n"), Some(vec![]));

        // P3-9: Spliced, pasted, and `-D` RHS time macros.
        for tm in [
            b"const char *t = __TI\\\nME__;\n".as_slice(),
            b"const char *t = __TI\\ \x0c\nME__;\n",
            b"const char *t = __TI\\\n\rME__;\n",
            b"const char *d = __DA\\\r\nTE__;\n",
        ] {
            assert!(contains_time_macro(tm), "expected time macro for {tm:?}");
        }
        assert!(suspicious_define_value("T=__TIME__"));
        assert!(suspicious_define_value("D=__DATE__"));
        assert!(suspicious_define_value("TS=__TIMESTAMP__"));
        assert!(!suspicious_define_value("__TIME__="));
        assert!(!suspicious_define_value("__TIMESTAMP__="));
        for pasted_time in ["#define T __TI##ME__\n", "#define T __DA##TE__\n", "#define T(x) __TI##x\n"] {
            assert!(scan_include_probes(pasted_time.as_bytes()).is_none(), "expected None for {pasted_time:?}");
        }
    }
}
