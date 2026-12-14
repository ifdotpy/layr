//! First-class 3-way merge and structured conflicts stored directly in commits (ADR-0004).

use layr_api::ConflictHunk;
use serde::{Deserialize, Serialize};
use similar::TextDiff;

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

/// Detect whether file content (UTF-8 or binary) still carries unresolved Layr/Git conflict markers.
pub fn contains_conflict_markers(bytes: &[u8]) -> bool {
    let (mut has_start, mut has_mid, mut has_end) = (false, false, false);
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.starts_with(b"<<<<<<< ") {
            has_start = true;
        } else if line == b"=======" {
            has_mid = true;
        } else if line.starts_with(b">>>>>>> ") {
            has_end = true;
        }
        if has_start && has_mid && has_end {
            return true;
        }
    }
    false
}

/// Three-way merge of UTF-8 text (or binary fallback). Never aborts: unresolved
/// conflicts are materialized cleanly with diff3 markers and `has_conflicts = true`.
pub fn merge_3way(base: &[u8], ours: &[u8], theirs: &[u8]) -> MergeOutcome {
    merge_3way_for_path(None, base, ours, theirs)
}

pub fn merge_3way_for_path(_path: Option<&str>, base: &[u8], ours: &[u8], theirs: &[u8]) -> MergeOutcome {
    merge_text(base, ours, theirs, false).0
}

/// Git's `merge=union` for one file, limited to pure insertions: where both sides inserted
/// lines at the same place, keep ours, then theirs, without markers. Returns the content and
/// the number of such regions. Returns `None` when any region also changed existing lines, or
/// for binary content: that stays a normal conflict.
pub fn merge_3way_union(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<(Vec<u8>, usize)> {
    let (res, regions) = merge_text(base, ours, theirs, true);
    (!res.has_conflicts).then_some((res.content, regions))
}

fn merge_text(base: &[u8], ours: &[u8], theirs: &[u8], union: bool) -> (MergeOutcome, usize) {
    let mut union_regions = 0usize;
    if ours == theirs {
        return (MergeOutcome { content: ours.to_vec(), has_conflicts: false, auto_resolved: false }, 0);
    }
    if ours == base {
        return (MergeOutcome { content: theirs.to_vec(), has_conflicts: false, auto_resolved: false }, 0);
    }
    if theirs == base {
        return (MergeOutcome { content: ours.to_vec(), has_conflicts: false, auto_resolved: false }, 0);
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
        return (MergeOutcome { content: marker, has_conflicts: true, auto_resolved: false }, 0);
    };

    let base_lines: Vec<&str> = b_str.lines().collect();
    let ours_lines: Vec<&str> = o_str.lines().collect();
    let theirs_lines: Vec<&str> = t_str.lines().collect();

    let ours_hunks = line_edits(&base_lines, &ours_lines);
    let theirs_hunks = line_edits(&base_lines, &theirs_lines);

    let mut out: Vec<String> = Vec::new();
    let mut has_conflicts = false;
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
                    } else if union && span_start == span_end {
                        union_regions += 1;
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
    (MergeOutcome { content: joined.into_bytes(), has_conflicts, auto_resolved: false }, union_regions)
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

/// Unified text, file counts and hunk ranges come from the same edit script.
#[derive(Default)]
pub struct Diff {
    pub patch: String,
    pub stat: String,
    pub ranges: String,
    pub files: usize,
    pub(crate) hash: blake3::Hasher,
    count: usize,
    summary: bool,
    selection: Option<usize>,
    skip_stat: bool,
    skip_ranges: bool,
}

impl Diff {
    pub fn new(summary: bool, selection: Option<usize>) -> Self {
        Self { summary, selection, ..Self::default() }
    }

    /// Avoid generating summaries that the caller will discard.
    pub fn summaries(mut self, stat: bool, ranges: bool) -> Self {
        self.skip_stat = !stat;
        self.skip_ranges = !ranges;
        self
    }

    pub fn id(&self) -> String {
        self.hash.finalize().to_hex()[..16].to_owned()
    }

    pub(crate) fn file(&mut self, path: &str, old: Option<(Vec<u8>, u32)>, new: Option<(Vec<u8>, u32)>) {
        let (a, am) = old.unwrap_or_default();
        let (b, bm) = new.unwrap_or_default();
        let same_bytes = a == b;
        if same_bytes && am == bm { return; }
        self.files += 1;
        self.hash.update(path.as_bytes()).update(&[0]);
        for (bytes, mode) in [(&a, am), (&b, bm)] {
            self.hash.update(&mode.to_le_bytes()).update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
        }
        // A selected hunk still needs the input hash of every subsequent file.
        if self.skip_ranges && self.skip_stat && self.selection.is_some_and(|n| n <= self.count) { return; }
        use std::fmt::Write;
        let escaped;
        let name = if path.chars().any(char::is_control) { escaped = format!("{path:?}"); &escaped } else { path };
        let mut first = true;
        if !self.skip_ranges { self.ranges.push_str(name); }
        let mut emit = |range: &dyn std::fmt::Display, patch: &dyn std::fmt::Display, binary: bool| {
            self.count += 1;
            if !self.skip_ranges { write!(self.ranges, " {}{range}", self.count).unwrap(); }
            if !self.summary && self.selection.is_none_or(|n| n == self.count) {
                if first && !binary { writeln!(self.patch, "--- a/{name}\n+++ b/{name}").unwrap(); }
                write!(self.patch, "{patch}").unwrap();
                first = false;
            }
        };
        if same_bytes || (am != bm && am != 0 && bm != 0) {
            let mode = |m| std::fmt::from_fn(move |f| {
                if m == 0 { f.write_str("absent") } else { write!(f, "{m:06o}") }
            });
            emit(&":mode", &format_args!("# mode {} -> {}\n", mode(am), mode(bm)), false);
        }
        let (mut adds, mut dels) = (0, 0);
        let mut binary = false;
        if !same_bytes && let (Ok(x), Ok(y)) = (std::str::from_utf8(&a), std::str::from_utf8(&b))
            && !x.contains('\0') && !y.contains('\0')
        {
            let script = TextDiff::from_lines(x, y);
            if !self.skip_stat {
                for op in script.ops().iter().filter(|op| op.tag() != similar::DiffTag::Equal) {
                    adds += op.new_range().len();
                    dels += op.old_range().len();
                }
            }
            if !self.summary || !self.skip_ranges {
                for hunk in script.unified_diff().iter_hunks() {
                    emit(&hunk.header(), &hunk, false);
                }
            }
        } else if !same_bytes {
            binary = true;
            emit(&":bin", &format_args!("Binary files a/{name} and b/{name} differ\n"), true);
        }
        if !self.skip_ranges { self.ranges.push('\n'); }
        if !self.skip_stat {
            if binary { writeln!(self.stat, "{name} | Bin").unwrap(); }
            else { writeln!(self.stat, "{name} | +{adds} -{dels}").unwrap(); }
        }
    }
}

pub fn unified_diff(path: &str, old: &[u8], new: &[u8]) -> String {
    let mut diff = Diff::default().summaries(false, false);
    diff.file(path, Some((old.to_vec(), 0o100644)), Some((new.to_vec(), 0o100644)));
    diff.patch
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectable_diff_outputs_share_content_and_skip_unrequested_text() {
        let render = |mut diff: Diff| {
            for path in ["first", "second"] {
                diff.file(path, None, Some((b"line\n".to_vec(), 0o100644)));
            }
            diff
        };
        let full = render(Diff::default());
        let stats = render(Diff::new(true, None).summaries(true, false));
        let compact = render(Diff::new(true, None).summaries(false, true));
        let first = render(Diff::new(false, Some(1)).summaries(false, false));
        assert_eq!(stats.stat, full.stat);
        assert!(stats.patch.is_empty() && stats.ranges.is_empty());
        assert_eq!(compact.ranges, full.ranges);
        assert!(compact.patch.is_empty() && compact.stat.is_empty());
        assert_eq!(first.id(), compact.id());
        assert!(first.stat.is_empty() && first.ranges.is_empty());
        assert!(first.patch.contains("first") && !first.patch.contains("second"));
    }

    #[test]
    fn union_keeps_both_appends_ours_first_and_refuses_rewrites() {
        let base = b"# Log\n\n## D001\nfirst\n";
        let ours = b"# Log\n\n## D001\nfirst\n\n## D002\ntarget entry\n";
        let theirs = b"# Log\n\n## D001\nfirst\n\n## D003\nreplayed entry\n";
        // Without union this is a conflict, and the plain merge does not change.
        let plain = merge_3way(base, ours, theirs);
        assert!(plain.has_conflicts);
        assert_eq!(merge_3way_for_path(Some("docs/decision-log.md"), base, ours, theirs), plain);
        let (content, regions) = merge_3way_union(base, ours, theirs).unwrap();
        assert_eq!(regions, 1);
        assert_eq!(content, b"# Log\n\n## D001\nfirst\n\n## D002\ntarget entry\n\n## D003\nreplayed entry\n".to_vec());
        assert!(!contains_conflict_markers(&content));

        // Two separate insertion points are two regions.
        let base2 = b"a\nb\n";
        let (content, regions) = merge_3way_union(base2, b"a\nx\nb\ny\n", b"a\nX\nb\nY\n").unwrap();
        assert_eq!((content, regions), (b"a\nx\nX\nb\ny\nY\n".to_vec(), 2));

        // Both sides rewrote the same existing line: a real conflict, even with union.
        assert!(merge_3way_union(base, b"# Log\n\n## D001\nours\n", b"# Log\n\n## D001\ntheirs\n").is_none());
        // One append plus one rewrite of existing lines in the same file: still a conflict.
        assert!(merge_3way_union(base2, b"a\nx\nb\nours\n", b"a\nX\ntheirs\n").is_none());
        // Binary content never takes union.
        assert!(merge_3way_union(b"\xff", b"\xff\x01", b"\xff\x02").is_none());
    }

    #[test]
    fn same_anchor_inserts_produce_explicit_diff3_conflicts() {
        let base = b"pub fn existing() -> i32 {\n    1\n}\n";
        let ours = b"// invariant A\npub fn existing() -> i32 {\n    1\n}\n\n#[must_use]\npub const fn allows_hedge() -> bool {\n    true\n}\n";
        let theirs = b"// invariant B\npub fn existing() -> i32 {\n    1\n}\n\n#[must_use]\npub const fn allows_one_way() -> bool {\n    false\n}\n";
        let res = merge_3way(base, ours, theirs);
        assert!(res.has_conflicts, "pure 3-way merge must surface same-anchor inserts as conflicts");
        assert!(!res.auto_resolved);
        assert_eq!(extract_conflict_hunks("src/lib.rs", &res.content).len(), 2);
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

        // Distinct Rust `use` imports at the same anchor also conflict under pure 3-way merge.
        let uours2 = b"use a::Alpha;\nfn main() {}\n";
        let utheirs2 = b"use b::Beta;\nfn main() {}\n";
        assert!(merge_3way(ubase, uours2, utheirs2).has_conflicts);

        // TOML/JSON duplicate-key hazards -> must conflict!
        let tbase = b"[net]\n";
        let tours = b"[net]\nport = 80\n";
        let ttheirs = b"[net]\n\"port\" = 443\n";
        assert!(merge_3way(tbase, tours, ttheirs).has_conflicts);
        let jbase = b"{\n}\n";
        let jours = b"{\n\"mode\": \"a=b\",\n}\n";
        let jtheirs = b"{\n\"mode\": \"c=d\",\n}\n";
        assert!(merge_3way(jbase, jours, jtheirs).has_conflicts);

        // C preprocessor directives (#define / #include) and inline `/* ... */ code` must conflict!
        let pbase = b"int x = 0;\n";
        let pours = b"#define LIMIT 10\nint x = 0;\n";
        let ptheirs = b"#define LIMIT 20\nint x = 0;\n";
        assert!(merge_3way(pbase, pours, ptheirs).has_conflicts);
        let c_inline_ours = b"/* a */ int level = 1;\nint x = 0;\n";
        let c_inline_theirs = b"/* b */ int level = 2;\nint x = 0;\n";
        assert!(merge_3way(pbase, c_inline_ours, c_inline_theirs).has_conflicts);

        // Binary conflict markers with invalid UTF-8 bytes must still be detected!
        let bin_out = merge_3way(b"\x00\xff", b"\x00\xfe\x80", b"\x00\xfd\x90");
        assert!(bin_out.has_conflicts);
        assert!(contains_conflict_markers(&bin_out.content));

        // Round 15: Rust multiline raw string / normal string / block comment must NEVER union-merge `//...`!
        let rbase = b"const URLS: &str = r#\"\nhttps://example.com\n\"#;\n";
        let rours = b"const URLS: &str = r#\"\n//prod.example/a\nhttps://example.com\n\"#;\n";
        let rtheirs = b"const URLS: &str = r#\"\n//staging.example/b\nhttps://example.com\n\"#;\n";
        assert!(merge_3way_for_path(Some("src/urls.rs"), rbase, rours, rtheirs).has_conflicts);
        let sbase = b"const S: &str = \"\nhead\n\";\n";
        let sours = b"const S: &str = \"\n//a\nhead\n\";\n";
        let stheirs = b"const S: &str = \"\n//b\nhead\n\";\n";
        assert!(merge_3way_for_path(Some("src/s.rs"), sbase, sours, stheirs).has_conflicts);

        // Round 16: inserting competing items right after an outer attribute (`#[cfg(any())]`) must conflict!
        let cfg_base = b"#[cfg(any())]\nfn anchor() {}\n";
        let cfg_ours = b"#[cfg(any())]\nfn a() { missing_a(); }\nfn anchor() {}\n";
        let cfg_theirs = b"#[cfg(any())]\nfn b() { missing_b(); }\nfn anchor() {}\n";
        assert!(merge_3way_for_path(Some("src/cfg.rs"), cfg_base, cfg_ours, cfg_theirs).has_conflicts);

        // Round 17 & 18: plain block comment + trailing line comment between outer attribute and insertion must still conflict!
        let cfg_blk_base = b"#[cfg(any())]\n/* describe why */\nfn anchor() {}\n";
        let cfg_blk_ours = b"#[cfg(any())]\n/* describe why */\nfn a() { missing_a(); }\nfn anchor() {}\n";
        let cfg_blk_theirs = b"#[cfg(any())]\n/* describe why */\nfn b() { missing_b(); }\nfn anchor() {}\n";
        assert!(merge_3way_for_path(Some("src/cfg_blk.rs"), cfg_blk_base, cfg_blk_ours, cfg_blk_theirs).has_conflicts);

        let cfg_mix_base = b"#[cfg(any())]\n/* rationale */ // end of note\nfn anchor() {}\n";
        let cfg_mix_ours = b"#[cfg(any())]\n/* rationale */ // end of note\nfn a() { missing_a(); }\nfn anchor() {}\n";
        let cfg_mix_theirs = b"#[cfg(any())]\n/* rationale */ // end of note\nfn b() { missing_b(); }\nfn anchor() {}\n";
        assert!(merge_3way_for_path(Some("src/cfg_mix.rs"), cfg_mix_base, cfg_mix_ours, cfg_mix_theirs).has_conflicts);

        // Round 19: spaced `# [cfg(any())]` must also conflict!
        let cfg_sp_base = b"# [cfg(any())]\nfn anchor() {}\n";
        let cfg_sp_ours = b"# [cfg(any())]\nfn a() { missing_a(); }\nfn anchor() {}\n";
        let cfg_sp_theirs = b"# [cfg(any())]\nfn b() { missing_b(); }\nfn anchor() {}\n";
        assert!(merge_3way_for_path(Some("src/cfg_sp.rs"), cfg_sp_base, cfg_sp_ours, cfg_sp_theirs).has_conflicts);

        // Round 20: insertions inside brace-delimited macro invocation `single! { }` must conflict!
        let mac_base = b"single! {\n}\n";
        let mac_ours = b"single! {\n    fn a() {}\n}\n";
        let mac_theirs = b"single! {\n    fn b() {}\n}\n";
        assert!(merge_3way_for_path(Some("src/mac.rs"), mac_base, mac_ours, mac_theirs).has_conflicts);
    }
}
