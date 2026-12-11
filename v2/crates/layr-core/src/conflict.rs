//! First-class 3-way merge and structured conflicts stored directly in commits (ADR-0004).

use layr_api::ConflictHunk;
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub content: Vec<u8>,
    pub has_conflicts: bool,
    #[serde(default)]
    pub auto_resolved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredConflict {
    pub base: Option<Vec<u8>>,
    pub ours: Option<Vec<u8>>,
    pub theirs: Option<Vec<u8>>,
}

pub const CONFLICT_START: &str = "<<<<<<< ours";
pub const CONFLICT_BASE: &str = "||||||| base";
pub const CONFLICT_MID: &str = "=======";
pub const CONFLICT_END: &str = ">>>>>>> theirs";

/// Detect whether file content still carries unresolved Layr/Git conflict markers.
pub fn contains_conflict_markers(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let has_start = text.lines().any(|l| l.starts_with("<<<<<<< "));
    let has_mid = text.lines().any(|l| l == "=======");
    let has_end = text.lines().any(|l| l.starts_with(">>>>>>> "));
    has_start && has_mid && has_end
}

/// Three-way merge of UTF-8 text (or binary fallback). Never aborts: unresolved
/// conflicts are materialized cleanly with diff3 markers and `has_conflicts = true`.
pub fn merge_3way(base: &[u8], ours: &[u8], theirs: &[u8]) -> MergeOutcome {
    if ours == theirs {
        return MergeOutcome { content: ours.to_vec(), has_conflicts: false, auto_resolved: false };
    }
    if ours == base {
        return MergeOutcome { content: theirs.to_vec(), has_conflicts: false, auto_resolved: false };
    }
    if theirs == base {
        return MergeOutcome { content: ours.to_vec(), has_conflicts: false, auto_resolved: false };
    }

    let (Ok(b_str), Ok(o_str), Ok(t_str)) = (
        std::str::from_utf8(base),
        std::str::from_utf8(ours),
        std::str::from_utf8(theirs),
    ) else {
        // Binary conflict: keep ours with a conflict flag
        let mut marker = Vec::new();
        marker.extend_from_slice(b"<<<<<<< ours (binary)\n");
        marker.extend_from_slice(ours);
        marker.extend_from_slice(b"\n=======\n");
        marker.extend_from_slice(theirs);
        marker.extend_from_slice(b"\n>>>>>>> theirs (binary)\n");
        return MergeOutcome { content: marker, has_conflicts: true, auto_resolved: false };
    };

    let base_lines: Vec<&str> = b_str.lines().collect();
    let ours_lines: Vec<&str> = o_str.lines().collect();
    let theirs_lines: Vec<&str> = t_str.lines().collect();

    let ours_hunks = line_edits(&base_lines, &ours_lines);
    let theirs_hunks = line_edits(&base_lines, &theirs_lines);

    let mut out: Vec<String> = Vec::new();
    let mut has_conflicts = false;
    let mut auto_resolved = false;
    let mut base_pos = 0usize;
    let mut oi = 0usize;
    let mut ti = 0usize;

    while oi < ours_hunks.len() || ti < theirs_hunks.len() {
        let next_o = ours_hunks.get(oi);
        let next_t = theirs_hunks.get(ti);

        match (next_o, next_t) {
            (Some(oh), Some(th)) => {
                // Non-overlapping: ours strictly before theirs
                if oh.base_end <= th.base_start && !(oh.base_start == oh.base_end && oh.base_start == th.base_start) {
                    emit_range(&base_lines, base_pos, oh.base_start, &mut out);
                    out.extend(oh.replacement.iter().cloned());
                    base_pos = oh.base_end;
                    oi += 1;
                } else if th.base_end <= oh.base_start && !(th.base_start == th.base_end && th.base_start == oh.base_start) {
                    emit_range(&base_lines, base_pos, th.base_start, &mut out);
                    out.extend(th.replacement.iter().cloned());
                    base_pos = th.base_end;
                    ti += 1;
                } else if oh == th {
                    emit_range(&base_lines, base_pos, oh.base_start, &mut out);
                    out.extend(oh.replacement.iter().cloned());
                    base_pos = oh.base_end;
                    oi += 1;
                    ti += 1;
                } else {
                    // Overlapping conflict span: coalesce all overlapping hunks
                    let span_start = oh.base_start.min(th.base_start);
                    let mut span_end = oh.base_end.max(th.base_end);
                    let o_start_idx = oi;
                    let t_start_idx = ti;
                    oi += 1;
                    ti += 1;
                    loop {
                        let mut grew = false;
                        while oi < ours_hunks.len() && ours_hunks[oi].base_start <= span_end {
                            span_end = span_end.max(ours_hunks[oi].base_end);
                            oi += 1;
                            grew = true;
                        }
                        while ti < theirs_hunks.len() && theirs_hunks[ti].base_start <= span_end {
                            span_end = span_end.max(theirs_hunks[ti].base_end);
                            ti += 1;
                            grew = true;
                        }
                        if !grew {
                            break;
                        }
                    }

                    emit_range(&base_lines, base_pos, span_start, &mut out);
                    let ours_span = apply_hunks_in_span(&base_lines, span_start, span_end, &ours_hunks[o_start_idx..oi]);
                    let theirs_span = apply_hunks_in_span(&base_lines, span_start, span_end, &theirs_hunks[t_start_idx..ti]);
                    if ours_span == theirs_span {
                        out.extend(ours_span);
                    } else if span_start == span_end && can_union_insert_spans(&ours_span, &theirs_span) {
                        auto_resolved = true;
                        out.extend(ours_span);
                        out.extend(theirs_span);
                    } else {
                        has_conflicts = true;
                        out.push(CONFLICT_START.to_string());
                        out.extend(ours_span);
                        out.push(CONFLICT_BASE.to_string());
                        for l in &base_lines[span_start..span_end] {
                            out.push((*l).to_string());
                        }
                        out.push(CONFLICT_MID.to_string());
                        out.extend(theirs_span);
                        out.push(CONFLICT_END.to_string());
                    }
                    base_pos = span_end;
                }
            }
            (Some(oh), None) => {
                emit_range(&base_lines, base_pos, oh.base_start, &mut out);
                out.extend(oh.replacement.iter().cloned());
                base_pos = oh.base_end;
                oi += 1;
            }
            (None, Some(th)) => {
                emit_range(&base_lines, base_pos, th.base_start, &mut out);
                out.extend(th.replacement.iter().cloned());
                base_pos = th.base_end;
                ti += 1;
            }
            (None, None) => break,
        }
    }

    emit_range(&base_lines, base_pos, base_lines.len(), &mut out);
    let mut joined = out.join("\n");
    if !joined.is_empty() && (o_str.ends_with('\n') || t_str.ends_with('\n')) {
        joined.push('\n');
    }
    MergeOutcome { content: joined.into_bytes(), has_conflicts, auto_resolved }
}

/// Conservative deterministic union rule for pure insert/insert collisions at the same anchor
/// (`span_start == span_end`). Auto-resolves ONLY strictly self-contained, disjoint additions:
/// 1. Pure comment-only blocks (`//`, `/*`, `*`, `*/`, or `#` non-attribute comments)
/// 2. Pure Markdown bullet lists (`- ` / `* `)
/// 3. Single-line Rust `use ...;` imports with distinct bound symbol names (no `*` / `{...}`)
/// 4. Complete, balanced Rust item declarations (`pub fn`/`fn`/`struct`/`enum`/`trait`/`type`/`const`/`static`/`mod`)
///    with known distinct declared names and no trailing dangling attributes (`#[...]`).
///
/// Anything ambiguous (imperative statements, bare `#[cfg(...)]` attributes, duplicate symbol names,
/// Python/JS imports, TOML/JSON assignments) preserves the diff3 conflict + `ConflictHunk`.
fn can_union_insert_spans(ours: &[String], theirs: &[String]) -> bool {
    let (Some(ok), Some(tk)) = (classify_union_block(ours), classify_union_block(theirs)) else {
        return false;
    };
    let ours_lines: HashSet<&str> = ours.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if ours_lines.is_empty() || theirs.iter().all(|s| s.trim().is_empty()) {
        return false;
    }
    let lines_disjoint = || {
        !theirs
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .any(|l| ours_lines.contains(l))
    };
    match (ok, tk) {
        (UnionBlock::Comments, UnionBlock::Comments)
        | (UnionBlock::MarkdownList, UnionBlock::MarkdownList) => lines_disjoint(),
        (UnionBlock::RustUses(o), UnionBlock::RustUses(t)) => {
            lines_disjoint() && !o.is_empty() && !t.is_empty() && o.is_disjoint(&t)
        }
        (UnionBlock::RustItems(o), UnionBlock::RustItems(t)) => {
            ours != theirs && !o.is_empty() && !t.is_empty() && o.is_disjoint(&t)
        }
        _ => false,
    }
}

enum UnionBlock {
    Comments,
    MarkdownList,
    RustUses(HashSet<String>),
    RustItems(HashSet<String>),
}

fn is_comment_line(t: &str) -> bool {
    t.starts_with("//")
        || t.starts_with("/*")
        || t.starts_with("*/")
        || (t.starts_with('*') && (t.len() == 1 || t.as_bytes()[1].is_ascii_whitespace()))
        || (t.starts_with('#') && !t.starts_with("#[") && !t.starts_with("#!["))
}

fn classify_union_block(lines: &[String]) -> Option<UnionBlock> {
    let non_empty: Vec<&str> = lines.iter().map(String::as_str).filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return None;
    }
    if non_empty.iter().all(|l| is_comment_line(l.trim())) {
        return Some(UnionBlock::Comments);
    }
    if non_empty.iter().all(|l| {
        let t = l.trim();
        t.starts_with("- ") || t.starts_with("* ")
    }) {
        return Some(UnionBlock::MarkdownList);
    }
    if non_empty.iter().all(|l| {
        let t = l.trim();
        is_comment_line(t) || ((t.starts_with("use ") || t.starts_with("pub use ")) && t.ends_with(';'))
    }) && non_empty.iter().any(|l| {
        let t = l.trim();
        t.starts_with("use ") || t.starts_with("pub use ")
    }) {
        return extract_rust_use_bindings(&non_empty).map(UnionBlock::RustUses);
    }
    parse_complete_rust_item_names(&non_empty).map(UnionBlock::RustItems)
}

fn extract_rust_use_bindings(non_empty: &[&str]) -> Option<HashSet<String>> {
    let mut names = HashSet::new();
    for raw in non_empty {
        let t = raw.trim();
        if is_comment_line(t) {
            continue;
        }
        let body = t.strip_prefix("pub use ").or_else(|| t.strip_prefix("use "))?.strip_suffix(';')?.trim();
        if body.contains('{') || body.contains('*') || body.contains(',') {
            return None;
        }
        let bound = body.rsplit_once(" as ").map(|(_, a)| a.trim()).unwrap_or_else(|| body.rsplit("::").next().unwrap_or("").trim());
        if bound.is_empty() || !bound.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        names.insert(bound.to_string());
    }
    Some(names)
}

fn is_safe_rust_attr(t: &str) -> bool {
    matches!(t, "#[test]" | "#[ignore]" | "#[must_use]" | "#[cfg(test)]")
        || [
            "#[ignore ", "#[ignore=", "#[must_use(", "#[must_use ",
            "#[doc", "#[allow(", "#[inline", "#[derive(", "#[should_panic",
        ]
        .iter()
        .any(|p| t.starts_with(p))
}

fn scan_delimiters(line: &str, braces: &mut i32, parens: &mut i32, brackets: &mut i32) -> bool {
    let (mut in_str, mut escaped) = (false, false);
    for ch in line.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => *braces += 1,
            '}' => { *braces -= 1; if *braces < 0 { return false; } }
            '(' => *parens += 1,
            ')' => { *parens -= 1; if *parens < 0 { return false; } }
            '[' => *brackets += 1,
            ']' => { *brackets -= 1; if *brackets < 0 { return false; } }
            _ => {}
        }
    }
    true
}

/// Single-pass validator & declared-name extractor for complete, balanced Rust items.
fn parse_complete_rust_item_names(non_empty: &[&str]) -> Option<HashSet<String>> {
    let last_t = non_empty.last()?.trim();
    if last_t.starts_with("#[") || last_t.starts_with("#![") {
        return None;
    }
    let (mut braces, mut parens, mut brackets) = (0i32, 0i32, 0i32);
    let mut names = HashSet::new();
    let mut pending_attr = false;
    for raw in non_empty {
        let t = raw.trim();
        if is_comment_line(t) {
            continue;
        }
        if braces == 0 && parens == 0 && brackets == 0 {
            if t.starts_with("#[") || t.starts_with("#![") {
                if !is_safe_rust_attr(t) || !scan_delimiters(t, &mut braces, &mut parens, &mut brackets) {
                    return None;
                }
                pending_attr = true;
                continue;
            }
            names.insert(extract_rust_item_decl_name(t)?);
            pending_attr = false;
        }
        if !scan_delimiters(t, &mut braces, &mut parens, &mut brackets) {
            return None;
        }
    }
    (!names.is_empty() && !pending_attr && braces == 0 && parens == 0 && brackets == 0).then_some(names)
}

fn extract_rust_item_decl_name(trimmed: &str) -> Option<String> {
    let mut s = trimmed;
    if let Some(rest) = s.strip_prefix("pub(") {
        s = rest.split_once(')')?.1.trim_start();
    } else if let Some(rest) = s.strip_prefix("pub ") {
        s = rest.trim_start();
    }
    for qual in ["const ", "async "] {
        if let Some(rest) = s.strip_prefix(qual) {
            // Keep `const NAME` as a `const` item when not followed by `fn `.
            if qual == "const " && !rest.trim_start().starts_with("fn ") {
                break;
            }
            s = rest.trim_start();
        }
    }
    if s.starts_with("static mut ") {
        return None;
    }
    let rest = ["fn ", "struct ", "enum ", "trait ", "type ", "const ", "static ", "mod "]
        .iter()
        .find_map(|kw| s.strip_prefix(kw))?;
    let ident: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!ident.is_empty()).then_some(ident)
}

/// Extract compact structured conflict hunks (±2 context lines) from a merged file containing
/// Layr/Git diff3 conflict markers. Returns an empty vec for binary or conflict-free content.
pub fn extract_conflict_hunks(path: &str, bytes: &[u8]) -> Vec<ConflictHunk> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut hunks = Vec::new();
    let mut i = 0usize;
    let cap_line = |s: &str| -> String {
        if s.len() <= 400 {
            s.to_string()
        } else {
            format!("{}…", &s[..s.floor_char_boundary(400)])
        }
    };
    while i < lines.len() {
        if lines[i].starts_with("<<<<<<< ") {
            let start_idx = i;
            let before_start = start_idx.saturating_sub(2);
            let before: Vec<String> = lines[before_start..start_idx]
                .iter()
                .map(|s| cap_line(s))
                .collect();
            i += 1;
            let mut ours = Vec::new();
            let mut base = Vec::new();
            let mut theirs = Vec::new();
            enum Section {
                Ours,
                Base,
                Theirs,
            }
            let mut sec = Section::Ours;
            let mut closed = false;
            while i < lines.len() {
                let l = lines[i];
                if l.starts_with("||||||| ") {
                    sec = Section::Base;
                } else if l == "=======" {
                    sec = Section::Theirs;
                } else if l.starts_with(">>>>>>> ") {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    match sec {
                        Section::Ours => ours.push(cap_line(l)),
                        Section::Base => base.push(cap_line(l)),
                        Section::Theirs => theirs.push(cap_line(l)),
                    }
                }
                i += 1;
            }
            if closed {
                let after_end = (i + 2).min(lines.len());
                let after: Vec<String> = lines[i..after_end]
                    .iter()
                    .take_while(|l| !l.starts_with("<<<<<<< "))
                    .map(|s| cap_line(s))
                    .collect();
                hunks.push(ConflictHunk {
                    path: path.to_string(),
                    line: start_idx + 1,
                    before,
                    ours,
                    base,
                    theirs,
                    after,
                });
            }
        } else {
            i += 1;
        }
    }
    hunks
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Hunk {
    base_start: usize,
    base_end: usize,
    replacement: Vec<String>,
}

fn line_edits(base: &[&str], side: &[&str]) -> Vec<Hunk> {
    let diff = TextDiff::from_slices(base, side);
    let mut hunks = Vec::new();
    for op in diff.ops() {
        use similar::DiffOp;
        match *op {
            DiffOp::Equal { .. } => {}
            DiffOp::Delete { old_index, old_len, .. } => {
                hunks.push(Hunk {
                    base_start: old_index,
                    base_end: old_index + old_len,
                    replacement: Vec::new(),
                });
            }
            DiffOp::Insert { old_index, new_index, new_len } => {
                hunks.push(Hunk {
                    base_start: old_index,
                    base_end: old_index,
                    replacement: side[new_index..new_index + new_len].iter().map(|s| (*s).to_string()).collect(),
                });
            }
            DiffOp::Replace { old_index, old_len, new_index, new_len } => {
                hunks.push(Hunk {
                    base_start: old_index,
                    base_end: old_index + old_len,
                    replacement: side[new_index..new_index + new_len].iter().map(|s| (*s).to_string()).collect(),
                });
            }
        }
    }
    hunks
}

fn emit_range(base: &[&str], from: usize, to: usize, out: &mut Vec<String>) {
    if from < to {
        for l in &base[from..to] {
            out.push((*l).to_string());
        }
    }
}

fn apply_hunks_in_span(base: &[&str], start: usize, end: usize, hunks: &[Hunk]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = start;
    for h in hunks {
        emit_range(base, cur, h.base_start, &mut out);
        out.extend(h.replacement.iter().cloned());
        cur = h.base_end;
    }
    emit_range(base, cur, end, &mut out);
    out
}

/// Render a human-readable unified diff between two text buffers.
pub fn unified_diff(path: &str, old: &[u8], new: &[u8]) -> String {
    if old == new {
        return String::new();
    }
    match (std::str::from_utf8(old), std::str::from_utf8(new)) {
        (Ok(o), Ok(n)) => {
            let diff = TextDiff::from_lines(o, n);
            diff.unified_diff()
                .context_radius(3)
                .header(&format!("a/{path}"), &format!("b/{path}"))
                .to_string()
        }
        _ => format!("Binary files a/{path} and b/{path} differ\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_auto_resolves_disjoint_top_comments_and_helper_fns() {
        let base = b"pub fn existing() -> i32 {\n    1\n}\n";
        let ours = b"// invariant A\npub fn existing() -> i32 {\n    1\n}\n\n#[must_use]\npub const fn allows_hedge() -> bool {\n    true\n}\n";
        let theirs = b"// invariant B\npub fn existing() -> i32 {\n    1\n}\n\n#[must_use]\npub const fn allows_one_way() -> bool {\n    false\n}\n";
        let res = merge_3way(base, ours, theirs);
        assert!(!res.has_conflicts, "disjoint item/comment inserts with shared #[must_use] and `}}` must auto-resolve");
        assert!(res.auto_resolved);
        let text = String::from_utf8(res.content).unwrap();
        assert!(text.contains("// invariant A"));
        assert!(text.contains("// invariant B"));
        assert!(text.contains("pub const fn allows_hedge()"));
        assert!(text.contains("pub const fn allows_one_way()"));
    }

    #[test]
    fn duplicate_decl_or_imperative_body_insert_still_conflicts_with_hunks() {
        // Same function name added by both sides -> must NOT silently duplicate!
        let base = b"pub fn existing() {}\n";
        let ours = b"pub fn existing() {}\npub fn clamp(x: i32) -> i32 { x.max(0) }\n";
        let theirs = b"pub fn existing() {}\npub fn clamp(x: i32) -> i32 { x.max(1) }\n";
        let res = merge_3way(base, ours, theirs);
        assert!(res.has_conflicts);
        let hunks = extract_conflict_hunks("src/lib.rs", &res.content);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].path, "src/lib.rs");
        assert!(hunks[0].ours[0].contains("x.max(0)"));
        assert!(hunks[0].theirs[0].contains("x.max(1)"));

        // Competing imperative statements inside a function body -> must conflict!
        let fbase = b"fn f(x: i32) -> i32 {\n    x\n}\n";
        let fours = b"fn f(x: i32) -> i32 {\n    if x < 0 { return 0; }\n    x\n}\n";
        let ftheirs = b"fn f(x: i32) -> i32 {\n    if x < 0 { return -1; }\n    x\n}\n";
        let fres = merge_3way(fbase, fours, ftheirs);
        assert!(fres.has_conflicts);
        assert_eq!(extract_conflict_hunks("src/f.rs", &fres.content).len(), 1);

        // Comment + return statement -> must conflict!
        let cbase = b"def f():\n    pass\n";
        let cours = b"def f():\n    # branch a\n    return 0\n    pass\n";
        let ctheirs = b"def f():\n    # branch b\n    return 1\n    pass\n";
        assert!(merge_3way(cbase, cours, ctheirs).has_conflicts);

        // Dangling #[cfg(...)] attributes above the same fn -> must conflict!
        let abase = b"pub fn foo() {}\n";
        let aours = b"#[cfg(unix)]\npub fn foo() {}\n";
        let atheirs = b"#[cfg(windows)]\npub fn foo() {}\n";
        assert!(merge_3way(abase, aours, atheirs).has_conflicts);

        // Colliding import symbol bindings -> must conflict!
        let ubase = b"fn main() {}\n";
        let uours = b"use a::Client;\nfn main() {}\n";
        let utheirs = b"use b::Client;\nfn main() {}\n";
        assert!(merge_3way(ubase, uours, utheirs).has_conflicts);

        // Distinct Rust `use` imports -> auto-resolve cleanly!
        let uours2 = b"use a::Alpha;\nfn main() {}\n";
        let utheirs2 = b"use b::Beta;\nfn main() {}\n";
        assert!(!merge_3way(ubase, uours2, utheirs2).has_conflicts);

        // TOML/JSON duplicate-key hazards -> must conflict!
        let tbase = b"[net]\n";
        let tours = b"[net]\nport = 80\n";
        let ttheirs = b"[net]\n\"port\" = 443\n";
        assert!(merge_3way(tbase, tours, ttheirs).has_conflicts);
        let jbase = b"{\n}\n";
        let jours = b"{\n\"mode\": \"a=b\",\n}\n";
        let jtheirs = b"{\n\"mode\": \"c=d\",\n}\n";
        assert!(merge_3way(jbase, jours, jtheirs).has_conflicts);
    }
}
