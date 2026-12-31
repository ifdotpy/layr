//! Fail-closed C/C++ preprocessor probe scanner for Direct Mode (`layr-cc`).
//!
//! Direct Mode replays an object file without invoking the preprocessor by verifying the content
//! hashes of every file that affected compilation. Unobserved file-existence queries
//! (`__has_include`, `__has_include_next`, `__has_embed`) or user `#line` markers in framework
//! compiles can invalidate a cached hit silently.
//!
//! This module strips phase-2 line continuations and phase-3 comments cleanly (so benign text
//! such as `/* [???] */` or `#error "... __has_include ..."` does not disable Direct Mode),
//! extracts literal `__has_include` / `__has_include_next` header queries so the caller can pin
//! both hits and absent-path probes, and fails closed (`None`) on any macro-computed, pasted,
//! trigraph, digraph, or otherwise ambiguous construct.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IncludeProbe {
    pub(crate) is_next: bool,
    pub(crate) is_quoted: bool,
    pub(crate) name: String,
}

use std::collections::HashSet;

const HAZARD_QUERIES: [&str; 3] = ["__has_include", "__has_include_next", "__has_embed"];
const SAFE_COMPILER_QUERIES: [&str; 23] = [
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

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_trigraph_third(b: u8) -> bool {
    matches!(b, b'=' | b'/' | b'\'' | b'(' | b')' | b'!' | b'<' | b'>' | b'-')
}

fn skip_quoted(bytes: &[u8], mut i: usize) -> usize {
    let q = bytes[i];
    i += 1;
    while i < bytes.len() {
        let c = bytes[i];
        i += 1;
        if c == b'\\' && i < bytes.len() {
            i += 1;
        } else if c == q {
            break;
        }
    }
    i
}

/// Phase-2 backslash-newline splice and phase-3 comment stripping.
///
/// Fails closed if a real ISO C trigraph appears outside comments and strings.
/// Preserves string and character literals so comment markers inside literals do not truncate lines.
fn normalize_source(text: &str) -> Option<String> {
    let joined = if text.contains("\\\n") || text.contains("\\\r\n") {
        std::borrow::Cow::Owned(text.replace("\\\r\n", "").replace("\\\n", ""))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let bytes = joined.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let end = skip_quoted(bytes, i);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push(b' ');
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else if b == b'?' && i + 2 < bytes.len() && bytes[i + 1] == b'?' && is_trigraph_third(bytes[i + 2]) {
            return None;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn chain_matches_hazard(chain: &[(&str, bool)], hazard: &str) -> bool {
    if chain.iter().all(|(_, fixed)| *fixed) {
        let mut concat = String::new();
        for (tok, _) in chain {
            concat.push_str(tok);
        }
        return concat == hazard;
    }
    if let Some((first, true)) = chain.first()
        && !hazard.starts_with(first)
    {
        return false;
    }
    if let Some((last, true)) = chain.last()
        && !hazard.ends_with(last)
    {
        return false;
    }
    let mut cursor = 0usize;
    for (idx, (tok, fixed)) in chain.iter().enumerate() {
        if !*fixed {
            continue;
        }
        if idx + 1 == chain.len() {
            return cursor + tok.len() <= hazard.len();
        }
        let Some(rel) = hazard[cursor..].find(tok) else {
            return false;
        };
        cursor += rel + tok.len();
    }
    true
}

fn has_paste_hazard(body: &str, params: &[&str]) -> bool {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            i = skip_quoted(bytes, i);
            continue;
        }
        if !body[i..].starts_with("##") {
            i += 1;
            continue;
        }
        let left = prev_ident(body, i);
        let mut chain = vec![(left, !left.is_empty() && !params.contains(&left))];
        while body[i..].starts_with("##") {
            let j = skip_ws(bytes, i + 2);
            let mut k = j;
            while k < bytes.len() && is_ident_byte(bytes[k]) {
                k += 1;
            }
            let right = &body[j..k];
            chain.push((right, !right.is_empty() && !params.contains(&right)));
            i = skip_ws(bytes, k);
        }
        // Chains with no fixed part other than `_` (e.g. `x##_##v`) are guarded at `#if` call sites.
        if chain.iter().any(|(tok, fixed)| *fixed && *tok != "_")
            && HAZARD_QUERIES.iter().any(|h| chain_matches_hazard(&chain, h))
        {
            return true;
        }
    }
    false
}

fn skip_defined_hazard(s: &str, after_defined: usize, hazards: &[&str]) -> Option<usize> {
    let bytes = s.as_bytes();
    let j = skip_ws(bytes, after_defined);
    if j < bytes.len() && bytes[j] == b'(' {
        let close = find_matching_paren(s, j)?;
        return hazards.contains(&s[j + 1..close].trim()).then_some(close + 1);
    }
    let mut k = j;
    while k < bytes.len() && is_ident_byte(bytes[k]) {
        k += 1;
    }
    hazards.contains(&&s[j..k]).then_some(k)
}

fn prev_ident(s: &str, end: usize) -> &str {
    let bytes = s.as_bytes();
    let mut i = end;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let stop = i;
    while i > 0 && is_ident_byte(bytes[i - 1]) {
        i -= 1;
    }
    &s[i..stop]
}

fn is_trivial_warning_wrapper(params: &[&str], body: &str) -> bool {
    if params.len() != 1 {
        return false;
    }
    let mut inner = body.trim();
    while inner.starts_with('(') && find_matching_paren(inner, 0) == Some(inner.len() - 1) {
        inner = inner[1..inner.len() - 1].trim();
    }
    let Some(after) = inner.strip_prefix("__has_warning") else {
        return false;
    };
    let after = after.trim_start();
    if !after.starts_with('(') || find_matching_paren(after, 0) != Some(after.len() - 1) {
        return false;
    }
    after[1..after.len() - 1].trim() == params[0]
}

fn scan_define_has_include(body: &str, probes: &mut Vec<IncludeProbe>) -> Option<()> {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = skip_quoted(bytes, i);
        } else if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let ident = &body[start..i];
            if ident == "defined"
                && let Some(next) = skip_defined_hazard(body, i, &["__has_include"])
            {
                i = next;
            } else if ident == "__has_include" {
                let j = skip_ws(bytes, i);
                if j >= bytes.len() || bytes[j] != b'(' {
                    return None;
                }
                let close = find_matching_paren(body, j)?;
                // Only angle-bracket literals are allowed in `#define`: quoted resolution depends
                // on the expansion site's directory rather than the defining header.
                let (false, name) = parse_header_arg(&body[j + 1..close])? else {
                    return None;
                };
                probes.push(IncludeProbe { is_next: false, is_quoted: false, name });
                i = close + 1;
            }
        } else {
            let ch = body[i..].chars().next()?;
            i += ch.len_utf8();
        }
    }
    Some(())
}

fn scan_define_directive(rest: &str, probes: &mut Vec<IncludeProbe>, warning_wrappers: &mut HashSet<String>) -> Option<()> {
    let after_kw = rest.strip_prefix("define").unwrap_or("");
    let body_start = after_kw.trim_start();
    let bytes = body_start.as_bytes();
    let mut name_end = 0;
    while name_end < bytes.len() && is_ident_byte(bytes[name_end]) {
        name_end += 1;
    }
    if name_end == 0 {
        return None;
    }
    let name = &body_start[..name_end];
    let mut tail = &body_start[name_end..];
    let mut params: Vec<&str> = Vec::new();
    if let Some(after_lp) = tail.strip_prefix('(') {
        let rp = after_lp.find(')')?;
        params = after_lp[..rp].split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
        tail = &after_lp[rp + 1..];
    }
    let body = tail.trim();
    // Standard compatibility fallback in libc++/Darwin SDKs: `#define __has_include(x) 0`.
    if matches!(name, "__has_include" | "__has_include_next") && matches!(body, "0" | "(0)") {
        return Some(());
    }
    if contains_ident(body, "__has_embed")
        || contains_ident(body, "__has_include_next")
        || body.contains("%:%:")
        || has_paste_hazard(body, &params)
    {
        return None;
    }
    if contains_ident(body, "__has_include") {
        scan_define_has_include(body, probes)?;
    }
    if is_trivial_warning_wrapper(&params, body) {
        warning_wrappers.insert(name.to_string());
    } else if !matches!(body, "0" | "(0)") {
        // Keep `#else #define F(x) 0` fallbacks intact for trivial `__has_warning` wrappers.
        warning_wrappers.remove(name);
    }
    Some(())
}

fn contains_ident(text: &str, ident: &str) -> bool {
    let bytes = text.as_bytes();
    let pat = ident.as_bytes();
    let mut i = 0;
    while let Some(rel) = text[i..].find(ident) {
        let start = i + rel;
        let end = start + pat.len();
        let left_ok = start == 0 || !is_ident_byte(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        i = start + 1;
    }
    false
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_quoted(bytes, i),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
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
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        (!inner.is_empty() && !inner.contains(['<', '>', '"', '\n', '\r', '\u{FFFD}'])).then(|| (false, inner.to_string()))
    } else if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        (!inner.is_empty() && !inner.contains(['"', '\n', '\r', '\u{FFFD}'])).then(|| (true, inner.to_string()))
    } else {
        None
    }
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Scan a single `#if` / `#elif` expression, extracting literal `__has_include` /
/// `__has_include_next` probes and rejecting any unanalyzable file query, header literal,
/// `__has_` fragment, or non-empty chained call `)(arg)`.
fn scan_if_expr(expr: &str, probes: &mut Vec<IncludeProbe>, warning_wrappers: &HashSet<String>) -> Option<()> {
    let bytes = expr.as_bytes();
    let mut scrubbed = String::with_capacity(expr.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            let ident = &expr[start..i];
            if ident == "defined" {
                if let Some(next) = skip_defined_hazard(expr, i, &HAZARD_QUERIES) {
                    scrubbed.push_str(" 1 ");
                    i = next;
                    continue;
                }
                scrubbed.push_str(ident);
                continue;
            }
            if matches!(ident, "__has_include" | "__has_include_next") {
                let j = skip_ws(bytes, i);
                if j >= bytes.len() || bytes[j] != b'(' {
                    return None;
                }
                let close = find_matching_paren(expr, j)?;
                let (is_quoted, name) = parse_header_arg(&expr[j + 1..close])?;
                probes.push(IncludeProbe { is_next: ident == "__has_include_next", is_quoted, name });
                scrubbed.push_str(" 1 ");
                i = close + 1;
                continue;
            }
            if ident == "__has_embed" {
                return None;
            }
            if SAFE_COMPILER_QUERIES.contains(&ident) || warning_wrappers.contains(ident) {
                let j = skip_ws(bytes, i);
                if j < bytes.len() && bytes[j] == b'(' {
                    let close = find_matching_paren(expr, j)?;
                    scrubbed.push_str(" 1 ");
                    i = close + 1;
                    continue;
                }
                scrubbed.push_str(ident);
                continue;
            }
            if ident == "__has"
                || ident.starts_with("__has_")
                || ident.starts_with("_has_include")
                || ident.starts_with("_has_embed")
                || ident.starts_with("has_include")
                || ident.starts_with("has_embed")
            {
                // Unknown or partial query token (e.g. `C(__has, include)` or `D(_has_include)`).
                return None;
            }
            scrubbed.push_str(ident);
        } else {
            let ch = expr[i..].chars().next()?;
            scrubbed.push(ch);
            i += ch.len_utf8();
        }
    }

    // Fail closed on any remaining quoted string, parenthesized `<header>`, or non-empty `)(arg)`.
    if scrubbed.contains('"') || scrubbed.contains("__has_include") || scrubbed.contains("__has_embed") {
        return None;
    }
    let sb = scrubbed.as_bytes();
    let mut k = 0;
    while k < sb.len() {
        if sb[k] == b'(' {
            let next = skip_ws(sb, k + 1);
            if next < sb.len() && sb[next] == b'<' {
                return None;
            }
        } else if sb[k] == b')' {
            let next = skip_ws(sb, k + 1);
            if next < sb.len() && sb[next] == b'(' {
                let close = find_matching_paren(&scrubbed, next)?;
                if !scrubbed[next + 1..close].trim().is_empty() {
                    return None;
                }
            }
        }
        k += 1;
    }
    Some(())
}

/// Scan a source or header buffer for Direct Mode soundness and extract literal `__has_include` /
/// `__has_include_next` probes. Returns `None` if preprocessing is required.
pub(crate) fn scan_include_probes(bytes: &[u8], require_line_marker_guard: bool) -> Option<Vec<IncludeProbe>> {
    // Decode lossily so MacRoman/non-UTF-8 SDK comments (all preprocessor syntax is 7-bit ASCII)
    // do not disable Direct Mode; header path literals still reject U+FFFD in `parse_header_arg`.
    let text = String::from_utf8_lossy(bytes);
    let clean = normalize_source(&text)?;
    if contains_ident(&clean, "__has_embed") {
        return None;
    }
    let mut probes = Vec::new();
    let mut warning_wrappers = HashSet::new();
    for raw_line in clean.lines() {
        let trimmed = raw_line.trim_start();
        let rest = if let Some(r) = trimmed.strip_prefix('#') {
            r
        } else if let Some(r) = trimmed.strip_prefix("%:") {
            if require_line_marker_guard {
                return None;
            }
            r
        } else {
            if trimmed.contains("%:%:") {
                return None;
            }
            continue;
        };
        let rest = rest.trim_start();
        if rest.is_empty() {
            continue;
        }
        if rest.as_bytes()[0].is_ascii_digit()
            || (rest.starts_with("line") && rest[4..].starts_with(|c: char| c.is_ascii_whitespace()))
        {
            if require_line_marker_guard {
                return None;
            }
            continue;
        }
        if rest.starts_with("define") && rest[6..].starts_with(|c: char| c.is_ascii_whitespace()) {
            scan_define_directive(rest, &mut probes, &mut warning_wrappers)?;
            continue;
        }
        if let Some(name) = rest.strip_prefix("undef").filter(|t| t.starts_with(|c: char| c.is_ascii_whitespace())) {
            let trimmed_name = name.trim();
            if !trimmed_name.is_empty() {
                warning_wrappers.remove(trimmed_name);
            }
            continue;
        }
        if let Some(expr) = rest
            .strip_prefix("if")
            .filter(|t| t.starts_with(|c: char| c.is_ascii_whitespace() || c == '('))
            .or_else(|| rest.strip_prefix("elif").filter(|t| t.starts_with(|c: char| c.is_ascii_whitespace() || c == '(')))
        {
            scan_if_expr(expr, &mut probes, &warning_wrappers)?;
        }
    }
    Some(probes)
}

/// Conservative check for compiler command-line arguments (such as `-D...` or `-include ...`).
pub(crate) fn hidden_probe_arg(text: &str) -> bool {
    if text.contains("__has_embed")
        || text.contains("__has_include")
        || text.contains("##")
        || text.contains("%:")
        || text.contains("??")
    {
        return true;
    }
    text.split(['\r', '\n']).any(|line| {
        for rest in line.split('#').skip(1) {
            let cmd = rest.trim_start();
            if cmd.starts_with("line") || cmd.starts_with(['/', '\\']) || cmd.starts_with(|c: char| c.is_ascii_digit()) {
                return true;
            }
        }
        line.trim_end()
            .strip_suffix('\\')
            .is_some_and(|prefix| prefix.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '#' | '%' | ':')))
    })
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
            "#define P(x) __has_ ## x",
            "#define PROBE(a,b) a ## b\n#if PROBE(__has_,include)(<Foo/Opt.h>)\n#endif",
            "#define CAT(a,b) a ## b\n#if CAT(X,Y)(F)\n#endif",
            "#if __has_include(MACRO)\n#endif",
            "??=??=",
            "# 18 \"query.c\" 1",
            "#line 18",
            "#/**/ 18",
        ] {
            assert!(scan_include_probes(query.as_bytes(), true).is_none(), "expected None for {query:?}");
        }
    }

    #[test]
    fn accepts_real_sdk_comments_concat_macros_and_literal_probes() {
        let sample = b"\
/* [???] process and group IDs */
#define _LIBCPP_CONCAT_IMPL(_X, _Y) _X##_Y
#define INT64_C(v) (v ## LL)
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
        let probes = scan_include_probes(sample, true).expect("sample should be analyzable");
        assert_eq!(
            probes,
            vec![
                IncludeProbe { is_next: false, is_quoted: false, name: "stdint.h".into() },
                IncludeProbe { is_next: false, is_quoted: true, name: "opt.h".into() },
                IncludeProbe { is_next: true, is_quoted: false, name: "float.h".into() },
            ]
        );
        // Phase-2 spliced literal probe is tracked soundly rather than missed.
        assert_eq!(
            scan_include_probes(b"#if __has_\\\ninclude(<x.h>)\n#endif", true),
            Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "x.h".into() }])
        );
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
        let probes = scan_include_probes(queries, true).expect("SDK queries should be accepted");
        assert_eq!(probes, vec![IncludeProbe { is_next: false, is_quoted: false, name: "libDER/libDER.h".into() }]);

        for rejected in [
            "#define BAD_QUOTED __has_include(\"local.h\")",
            "#define BAD_NEXT __has_include_next(<x.h>)",
            "#define BAD_PARAM(x) __has_include(x)",
            "#if UNKNOWN_WRAP(\"-Wimplicit-fallthrough\")\n#endif",
            "#if __has_unknown_query(1)\n#endif",
        ] {
            assert!(scan_include_probes(rejected.as_bytes(), true).is_none(), "expected None for {rejected:?}");
        }
    }

    #[test]
    fn handles_macroman_comments_warning_fallback_and_paste_chains() {
        assert_eq!(
            scan_include_probes(b"/* CA\x92s key */\n#if __has_include(<stdint.h>)\n#endif", true),
            Some(vec![IncludeProbe { is_next: false, is_quoted: false, name: "stdint.h".into() }])
        );
        assert!(scan_include_probes(b"#if __has_include(\"bad\x92.h\")\n#endif", true).is_none());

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
";
        assert_eq!(scan_include_probes(fallback, true), Some(vec![]));

        for rejected in [
            "#define P(x) __has_ ## x",
            "#define Q(x) x ## _include",
            "#define C(a,b) a##_##b\n#if C(__has, include)(<x.h>)\n#endif",
            "#define D(x) _##x\n#if D(_has_include)(<x.h>)\n#endif",
        ] {
            assert!(scan_include_probes(rejected.as_bytes(), true).is_none(), "expected None for {rejected:?}");
        }
    }
}
