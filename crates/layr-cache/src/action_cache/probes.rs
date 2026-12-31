//! Fail-closed C/C++ preprocessor probe scanner for Direct Mode (`layr-cc`).
//!
//! Normalizes line endings, splices `\` + horizontal whitespace + `\n` outside C++11 raw
//! strings, strips C++14 digit separators and phase-3 comments onto single spaces, skips
//! non-conditional directives without opening `'`, extracts literal `__has_include` /
//! `__has_include_next` queries, and fails closed (`None`) on any ambiguous construct.

use std::borrow::Cow;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IncludeProbe {
    pub(crate) is_next: bool,
    pub(crate) is_quoted: bool,
    pub(crate) name: String,
}

const HAZARD_QUERIES: [&str; 3] = ["__has_include", "__has_include_next", "__has_embed"];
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

/// Phase-2 cursor that transparently skips `\` + `[ \t]*` + `\n`.
#[derive(Clone, Copy)]
struct Cur<'a>(&'a [u8], usize);

impl Cur<'_> {
    fn peek(&mut self) -> Option<u8> {
        while let Some(&b) = self.0.get(self.1) {
            if b == b'\\' {
                let mut j = self.1 + 1;
                while matches!(self.0.get(j), Some(b' ' | b'\t')) {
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

    fn try_skip_block(&mut self) -> Option<bool> {
        let mut p = *self;
        if p.next() != Some(b'/') || p.next() != Some(b'*') {
            return Some(false);
        }
        while let Some(b) = p.next() {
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

fn try_skip_raw(bytes: &[u8], start: usize) -> Option<Option<usize>> {
    let Some(paren) = (start..bytes.len().min(start + 17))
        .find(|&j| !bytes[j].is_ascii() || b" ()\\\t\x0b\x0c\n\r".contains(&bytes[j]))
        .filter(|&p| bytes[p] == b'(')
    else {
        return Some(None);
    };
    let pat = [b")".as_slice(), &bytes[start..paren], b"\""].concat();
    let end = bytes[paren + 1..].windows(pat.len()).position(|w| w == pat)?;
    Some(Some(paren + 1 + end + pat.len()))
}

fn normalize_source(text: &str) -> Option<String> {
    let lf = if text.contains('\r') { Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n")) } else { Cow::Borrowed(text) };
    let mut c = Cur(lf.as_bytes(), 0);
    let mut out = Vec::with_capacity(lf.len());
    // 0 = mid-line, 1 = line start, 2 = after `#` at line start, 3 = non-conditional directive body.
    let mut st = 1u8;
    while let Some(b) = c.peek() {
        if c.try_skip_block()? {
            if st != 3 {
                out.push(b' ');
            }
            continue;
        }
        c.next();
        match b {
            b'\n' => {
                out.push(b);
                st = 1;
            }
            b' ' | b'\t' if st != 3 => out.push(b),
            b'/' if c.peek() == Some(b'/') => {
                while c.peek().is_some_and(|n| n != b'\n') {
                    c.next();
                }
            }
            b'?' if {
                let mut p = c;
                p.next() == Some(b'?') && p.next().is_some_and(|n| b"=/'()!<>-".contains(&n))
            } =>
            {
                return None;
            }
            b'#' if st == 1 => {
                out.push(b);
                st = 2;
            }
            b'%' if st == 1 && c.peek() == Some(b':') => return None,
            b'"' | b'\'' if st != 3 => {
                st = 0;
                out.push(b);
                c.skip_quoted(b, Some(&mut out));
            }
            b'"' => c.skip_quoted(b, None),
            _ if st == 3 => {}
            _ if is_id_start(b) => {
                let start = out.len();
                out.push(b);
                while c.peek().is_some_and(is_id) {
                    out.push(c.next().unwrap());
                }
                if st == 2 {
                    st = match &out[start..] {
                        b"line" => return None,
                        b"pragma" | b"error" | b"warning" | b"ident" => 3,
                        _ => 0,
                    };
                } else {
                    st = 0;
                    if matches!(&out[start..], b"R" | b"u8R" | b"uR" | b"UR" | b"LR") && c.peek() == Some(b'"') {
                        let mut p = c;
                        p.next();
                        if let Some(end) = try_skip_raw(c.0, p.1)? {
                            out.truncate(start);
                            out.extend_from_slice(b"\"\"");
                            c.1 = end;
                        }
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
                        out.push(c.next().unwrap());
                        if b"eEpP".contains(&nb) && c.peek().is_some_and(|s| matches!(s, b'+' | b'-')) {
                            out.push(c.next().unwrap());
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
            let mut chain = vec![(left, fixed(left))];
            while body[i..].starts_with("##") {
                let j = skip_ws(bytes, i + 2);
                let k = take_ident(bytes, j);
                chain.push((&body[j..k], fixed(&body[j..k])));
                i = skip_ws(bytes, k);
            }
            if HAZARD_QUERIES.iter().any(|h| chain_matches_hazard(&chain, h)) {
                if chain.iter().any(|&(t, f)| f && t != "_") {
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
            b'"' | b'\'' => i = skip_quoted(bytes, i),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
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

fn strip_dir<'a>(rest: &'a str, kw: &str) -> Option<&'a str> {
    rest.strip_prefix(kw).filter(|t| t.as_bytes().first().is_some_and(|&b| !is_id(b)))
}

/// Shared scanner for `#define` bodies and `#if` / `#elif` expressions.
fn scan_expr(
    expr: &str,
    is_define: bool,
    probes: &mut Vec<IncludeProbe>,
    wrappers: &HashSet<String>,
    paste_macros: &HashSet<String>,
) -> Option<bool> {
    let bytes = expr.as_bytes();
    let arg_empty = |l, r| expr[l + 1..r].trim().is_empty();
    let (mut i, mut propagates_paste) = (0, false);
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
                if HAZARD_QUERIES.contains(&tok) {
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
                    i = find_matching_paren(expr, j)? + 1;
                }
            } else if is_suspicious_has(id) || (!is_define && (id.contains("__has_include") || id.contains("__has_embed"))) {
                return None;
            } else if paste_macros.contains(id) {
                if bytes.get(j) != Some(&b'(') {
                    propagates_paste |= is_define;
                } else {
                    let close = find_matching_paren(expr, j)?;
                    let k = skip_ws(bytes, close + 1);
                    if !is_define {
                        if !arg_empty(j, close) {
                            return None;
                        }
                    } else if bytes.get(k) == Some(&b'(') {
                        if !arg_empty(k, find_matching_paren(expr, k)?) {
                            return None;
                        }
                    } else {
                        propagates_paste = true;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    Some(propagates_paste)
}

fn scan_define(
    after_kw: &str,
    probes: &mut Vec<IncludeProbe>,
    wrappers: &mut HashSet<String>,
    paste_macros: &mut HashSet<String>,
) -> Option<()> {
    let s = after_kw.trim_start();
    let name_end = take_ident(s.as_bytes(), 0);
    if name_end == 0 {
        return None;
    }
    let name = &s[..name_end];
    let mut tail = &s[name_end..];
    let mut params = Vec::new();
    if let Some(after_lp) = tail.strip_prefix('(') {
        let rp = after_lp.find(')')?;
        for raw in after_lp[..rp].split(',').map(str::trim) {
            let p = if raw == "..." { "__VA_ARGS__" } else { raw.strip_suffix("...").map_or(raw, str::trim) };
            if !p.is_empty() {
                params.push(p);
            }
        }
        tail = &after_lp[rp + 1..];
    }
    let body = tail.trim();
    if matches!(name, "__has_include" | "__has_include_next") && matches!(body, "0" | "(0)") {
        return Some(());
    }
    if body.contains("%:%:") {
        return None;
    }
    let generic = inspect_pastes(body, &params)?;
    let propagates = scan_expr(body, true, probes, wrappers, paste_macros)?;
    if generic || propagates {
        paste_macros.insert(name.to_string());
    } else {
        paste_macros.remove(name);
    }
    fn unwrap_parens(mut s: &str) -> &str {
        while s.starts_with('(') && find_matching_paren(s, 0) == Some(s.len() - 1) {
            s = s[1..s.len() - 1].trim();
        }
        s
    }
    let is_warn_wrap = params.len() == 1
        && unwrap_parens(body)
            .strip_prefix("__has_warning")
            .map(str::trim_start)
            .is_some_and(|a| a.starts_with('(') && unwrap_parens(a) == params[0]);
    if is_warn_wrap {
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

/// Scan a source or header buffer for Direct Mode soundness and extract literal `__has_include` /
/// `__has_include_next` probes. Returns `None` if preprocessing is required.
pub(crate) fn scan_include_probes(bytes: &[u8]) -> Option<Vec<IncludeProbe>> {
    let clean = normalize_source(&String::from_utf8_lossy(bytes))?;
    if any_ident(&clean, |id| id == "__has_embed") {
        return None;
    }
    let (mut probes, mut wrappers, mut paste_macros) = (Vec::new(), HashSet::new(), HashSet::new());
    for raw_line in clean.lines() {
        let trimmed = raw_line.trim_start();
        let Some(rest) = trimmed.strip_prefix('#').map(str::trim_start) else {
            if trimmed.contains("%:%:") {
                return None;
            }
            continue;
        };
        if let Some(after_kw) = strip_dir(rest, "define") {
            scan_define(after_kw, &mut probes, &mut wrappers, &mut paste_macros)?;
        } else if let Some(name) = strip_dir(rest, "undef").map(str::trim).filter(|n| !n.is_empty()) {
            wrappers.remove(name);
            paste_macros.remove(name);
        } else if let Some(expr) = strip_dir(rest, "if").or_else(|| strip_dir(rest, "elif")) {
            scan_expr(expr, false, &mut probes, &wrappers, &paste_macros)?;
        }
    }
    Some(probes)
}

/// True when a `-D` macro value contains a suspicious `__has_*` / `has_include` / `has_embed` token.
pub(crate) fn suspicious_define_value(val: &str) -> bool {
    any_ident(val, |id| !SAFE_QUERIES.contains(&id) && is_suspicious_has(id))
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
}
