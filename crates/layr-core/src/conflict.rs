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

pub const CONFLICT_START: &str = "<<<<<<< ours";
pub const CONFLICT_BASE: &str = "||||||| base";
pub const CONFLICT_MID: &str = "=======";
pub const CONFLICT_END: &str = ">>>>>>> theirs";

/// Detect whether file content (UTF-8 or binary) still carries unresolved Layr/Git conflict markers.
pub fn contains_conflict_markers(bytes: &[u8]) -> bool {
    let any_line = |pred: fn(&[u8]) -> bool| bytes.split(|&b| b == b'\n').any(|raw| pred(raw.strip_suffix(b"\r").unwrap_or(raw)));
    any_line(|l| l.starts_with(b"<<<<<<< ")) && any_line(|l| l == b"=======") && any_line(|l| l.starts_with(b">>>>>>> "))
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
    let clean = |content: &[u8]| (MergeOutcome { content: content.to_vec(), has_conflicts: false, auto_resolved: false }, 0);
    if ours == theirs || theirs == base {
        return clean(ours);
    }
    if ours == base {
        return clean(theirs);
    }

    let (Ok(b_str), Ok(o_str), Ok(t_str)) = (std::str::from_utf8(base), std::str::from_utf8(ours), std::str::from_utf8(theirs))
    else {
        // Binary conflict: keep ours with a conflict flag
        let mut marker = Vec::new();
        marker.extend_from_slice(b"<<<<<<< ours (binary)\n");
        marker.extend_from_slice(ours);
        marker.extend_from_slice(b"\n=======\n");
        marker.extend_from_slice(theirs);
        marker.extend_from_slice(b"\n>>>>>>> theirs (binary)\n");
        return (MergeOutcome { content: marker, has_conflicts: true, auto_resolved: false }, 0);
    };

    let base_lines: Vec<&str> = b_str.split_inclusive('\n').collect();
    let ours_lines: Vec<&str> = o_str.split_inclusive('\n').collect();
    let theirs_lines: Vec<&str> = t_str.split_inclusive('\n').collect();
    let eol = if b_str.contains("\r\n") || (!b_str.contains('\n') && (o_str.contains("\r\n") || t_str.contains("\r\n"))) {
        "\r\n"
    } else {
        "\n"
    };

    let ours_hunks = line_edits(&base_lines, &ours_lines);
    let theirs_hunks = line_edits(&base_lines, &theirs_lines);

    let mut out: Vec<&str> = Vec::new();
    let mut has_conflicts = false;
    let mut base_pos = 0usize;
    let ensure_line_break = |out: &mut Vec<&str>| {
        if out.last().is_some_and(|l| !l.ends_with('\n')) {
            out.push(eol);
        }
    };

    let (mut ours_rem, mut theirs_rem) = (ours_hunks.as_slice(), theirs_hunks.as_slice());
    while let (Some((oh, o_tail)), Some((th, t_tail))) = (ours_rem.split_first(), theirs_rem.split_first()) {
        if oh == th {
            emit_hunk(&base_lines, oh, &mut base_pos, &mut out);
            (ours_rem, theirs_rem) = (o_tail, t_tail);
        } else if oh.precedes(th) {
            emit_hunk(&base_lines, oh, &mut base_pos, &mut out);
            ours_rem = o_tail;
        } else if th.precedes(oh) {
            emit_hunk(&base_lines, th, &mut base_pos, &mut out);
            theirs_rem = t_tail;
        } else {
            let span_start = oh.base_start.min(th.base_start);
            let mut span_end = oh.base_end.max(th.base_end);
            let (mut o_span, mut t_span) = (vec![oh], vec![th]);
            (ours_rem, theirs_rem) = (o_tail, t_tail);
            loop {
                if let Some(h) = pop_touching(&mut ours_rem, span_end) {
                    span_end = span_end.max(h.base_end);
                    o_span.push(h);
                } else if let Some(h) = pop_touching(&mut theirs_rem, span_end) {
                    span_end = span_end.max(h.base_end);
                    t_span.push(h);
                } else {
                    break;
                }
            }

            out.extend_from_slice(&base_lines[base_pos..span_start]);
            let ours_span = apply_hunks_in_span(&base_lines, span_start, span_end, &o_span);
            let theirs_span = apply_hunks_in_span(&base_lines, span_start, span_end, &t_span);
            if ours_span == theirs_span {
                out.extend(ours_span);
            } else if union && span_start == span_end {
                union_regions += 1;
                out.extend(ours_span);
                if !theirs_span.is_empty() {
                    ensure_line_break(&mut out);
                }
                out.extend(theirs_span);
            } else {
                has_conflicts = true;
                ensure_line_break(&mut out);
                out.push(CONFLICT_START);
                out.push(eol);
                out.extend(ours_span);
                ensure_line_break(&mut out);
                out.push(CONFLICT_BASE);
                out.push(eol);
                out.extend_from_slice(&base_lines[span_start..span_end]);
                ensure_line_break(&mut out);
                out.push(CONFLICT_MID);
                out.push(eol);
                out.extend(theirs_span);
                ensure_line_break(&mut out);
                out.push(CONFLICT_END);
                out.push(eol);
            }
            base_pos = span_end;
        }
    }
    for h in ours_rem.iter().chain(theirs_rem) {
        emit_hunk(&base_lines, h, &mut base_pos, &mut out);
    }

    out.extend_from_slice(&base_lines[base_pos..]);
    (MergeOutcome { content: out.concat().into_bytes(), has_conflicts, auto_resolved: false }, union_regions)
}

/// Extract compact structured conflict hunks (±2 context lines) from a merged file containing
/// Layr/Git diff3 conflict markers. Returns an empty vec for binary or conflict-free content.
pub fn extract_conflict_hunks(path: &str, bytes: &[u8]) -> Vec<ConflictHunk> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut hunks = Vec::new();
    let cap_line =
        |s: &str| -> String { if s.len() <= 400 { s.to_string() } else { format!("{}…", &s[..s.floor_char_boundary(400)]) } };
    let mut iter = lines.iter().copied().enumerate();
    while let Some((start_idx, line)) = iter.next() {
        if !line.starts_with("<<<<<<< ") {
            continue;
        }
        let before: Vec<String> = lines[start_idx.saturating_sub(2)..start_idx].iter().map(|s| cap_line(s)).collect();
        let (mut ours, mut base, mut theirs) = (Vec::new(), Vec::new(), Vec::new());
        enum Section {
            Ours,
            Base,
            Theirs,
        }
        let mut sec = Section::Ours;
        let mut end_idx = None;
        for (idx, l) in iter.by_ref() {
            if l.starts_with("||||||| ") {
                sec = Section::Base;
            } else if l == "=======" {
                sec = Section::Theirs;
            } else if l.starts_with(">>>>>>> ") {
                end_idx = Some(idx);
                break;
            } else {
                match sec {
                    Section::Ours => ours.push(cap_line(l)),
                    Section::Base => base.push(cap_line(l)),
                    Section::Theirs => theirs.push(cap_line(l)),
                }
            }
        }
        if let Some(end_idx) = end_idx {
            let after: Vec<String> =
                lines[end_idx + 1..].iter().take(2).take_while(|l| !l.starts_with("<<<<<<< ")).map(|s| cap_line(s)).collect();
            hunks.push(ConflictHunk { path: path.to_string(), line: start_idx + 1, before, ours, base, theirs, after });
        }
    }
    hunks
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Hunk<'s, 'l> {
    base_start: usize,
    base_end: usize,
    replacement: &'s [&'l str],
}

impl Hunk<'_, '_> {
    fn precedes(&self, other: &Hunk<'_, '_>) -> bool {
        self.base_start < other.base_start && self.base_end <= other.base_start
    }
}

fn emit_hunk<'l>(base: &[&'l str], h: &Hunk<'_, 'l>, base_pos: &mut usize, out: &mut Vec<&'l str>) {
    out.extend_from_slice(&base[*base_pos..h.base_start]);
    out.extend_from_slice(h.replacement);
    *base_pos = h.base_end;
}

fn pop_touching<'a, 's, 'l>(side: &mut &'a [Hunk<'s, 'l>], end: usize) -> Option<&'a Hunk<'s, 'l>> {
    let (h, rest) = side.split_first()?;
    if h.base_start > end {
        return None;
    }
    *side = rest;
    Some(h)
}

fn line_edits<'s, 'l>(base: &[&str], side: &'s [&'l str]) -> Vec<Hunk<'s, 'l>> {
    let diff = TextDiff::from_slices(base, side);
    diff.ops()
        .iter()
        .filter(|op| op.tag() != similar::DiffTag::Equal)
        .map(|op| {
            let old = op.old_range();
            let new = op.new_range();
            Hunk { base_start: old.start, base_end: old.end, replacement: &side[new] }
        })
        .collect()
}

fn apply_hunks_in_span<'l>(base: &[&'l str], start: usize, end: usize, hunks: &[&Hunk<'_, 'l>]) -> Vec<&'l str> {
    let mut out = Vec::new();
    let mut cur = start;
    for h in hunks {
        emit_hunk(base, h, &mut cur, &mut out);
    }
    out.extend_from_slice(&base[cur..end]);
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
        if same_bytes && am == bm {
            return;
        }
        self.files += 1;
        self.hash.update(path.as_bytes()).update(&[0]);
        for (bytes, mode) in [(&a, am), (&b, bm)] {
            self.hash.update(&mode.to_le_bytes()).update(&(bytes.len() as u64).to_le_bytes()).update(bytes);
        }
        // A selected hunk still needs the input hash of every subsequent file.
        if self.skip_ranges && self.skip_stat && self.selection.is_some_and(|n| n <= self.count) {
            return;
        }
        use std::fmt::Write;
        let escaped;
        let name = if path.chars().any(char::is_control) {
            escaped = format!("{path:?}");
            &escaped
        } else {
            path
        };
        let mut first = true;
        if !self.skip_ranges {
            self.ranges.push_str(name);
        }
        let mut emit = |range: &dyn std::fmt::Display, patch: &dyn std::fmt::Display, binary: bool| {
            self.count += 1;
            if !self.skip_ranges {
                write!(self.ranges, " {}{range}", self.count).unwrap();
            }
            if !self.summary && self.selection.is_none_or(|n| n == self.count) {
                if first && !binary {
                    writeln!(self.patch, "--- a/{name}\n+++ b/{name}").unwrap();
                }
                write!(self.patch, "{patch}").unwrap();
                first = false;
            }
        };
        if same_bytes || (am != bm && am != 0 && bm != 0) {
            let mode = |m| std::fmt::from_fn(move |f| if m == 0 { f.write_str("absent") } else { write!(f, "{m:06o}") });
            emit(&":mode", &format_args!("# mode {} -> {}\n", mode(am), mode(bm)), false);
        }
        let (mut adds, mut dels) = (0, 0);
        let mut binary = false;
        if !same_bytes {
            if let (Ok(x), Ok(y)) = (std::str::from_utf8(&a), std::str::from_utf8(&b))
                && !x.contains('\0')
                && !y.contains('\0')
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
            } else {
                binary = true;
                emit(&":bin", &format_args!("Binary files a/{name} and b/{name} differ\n"), true);
            }
        }
        if !self.skip_ranges {
            self.ranges.push('\n');
        }
        if !self.skip_stat {
            if binary {
                writeln!(self.stat, "{name} | Bin").unwrap();
            } else {
                writeln!(self.stat, "{name} | +{adds} -{dels}").unwrap();
            }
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
        let sel_stat = render(Diff::new(false, Some(1)).summaries(true, false));
        assert_eq!(stats.stat, full.stat);
        assert_eq!(sel_stat.stat, full.stat);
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

    #[test]
    fn conflict_markers_hunk_extraction_merge_edges_and_diff_golden() {
        // Incomplete marker sets must return false; full CRLF marker set returns true.
        assert!(!contains_conflict_markers(b"<<<<<<< ours\n=======\n"));
        assert!(!contains_conflict_markers(b"<<<<<<< ours\n>>>>>>> theirs\n"));
        assert!(!contains_conflict_markers(b"=======\n>>>>>>> theirs\n"));
        assert!(contains_conflict_markers(b"<<<<<<< ours\r\nfoo\r\n=======\r\nbar\r\n>>>>>>> theirs\r\n"));

        // Merge edges: both-side disjoint edits in both orders, chained overlap, identical edits, empty output.
        let m1 = merge_3way(b"1\n2\n3\n4\n", b"1a\n2\n3\n4\n", b"1\n2\n3\n4b\n");
        assert!(!m1.has_conflicts && m1.content == b"1a\n2\n3\n4b\n");
        let m2 = merge_3way(b"1\n2\n3\n4\n", b"1\n2\n3\n4b\n", b"1a\n2\n3\n4\n");
        assert!(!m2.has_conflicts && m2.content == b"1a\n2\n3\n4b\n");
        let m_empty = merge_3way(b"a\nb\n", b"b\n", b"a\n");
        assert!(!m_empty.has_conflicts && m_empty.content.is_empty());
        let m_chain = merge_3way(b"a\nb\nc\nd\ne\n", b"A1\nA2\nc\nD1\ne\n", b"a\nB1\nB2\nd\nE1\n");
        assert!(m_chain.has_conflicts);
        let chain_hunks = extract_conflict_hunks("chain.txt", &m_chain.content);
        assert_eq!(chain_hunks.len(), 1);
        assert_eq!(chain_hunks[0].base, vec!["a", "b", "c", "d", "e"]);

        // Hunk extraction golden: leading context, 2 adjacent conflicts, >400-byte multibyte cap, unclosed tail.
        let long_utf8 = format!("{}é{}", "x".repeat(399), "y".repeat(20));
        let doc = format!(
            "ctx0\nctx1\nctx2\n\
             <<<<<<< ours\n{long_utf8}\n||||||| base\nb1\n=======\nt1\n>>>>>>> theirs\n\
             <<<<<<< ours\no2\n=======\nt2\n>>>>>>> theirs\n\
             after1\nafter2\nafter3\n\
             <<<<<<< unclosed\ndangling\n"
        );
        let hunks = extract_conflict_hunks("f.txt", doc.as_bytes());
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].line, 4);
        assert_eq!(hunks[0].before, vec!["ctx1", "ctx2"]);
        assert!(hunks[0].ours[0].ends_with('…') && hunks[0].ours[0].len() <= 403);
        assert_eq!(hunks[0].base, vec!["b1"]);
        assert_eq!(hunks[0].theirs, vec!["t1"]);
        assert!(hunks[0].after.is_empty(), "adjacent conflict stops trailing context");
        assert_eq!(hunks[1].line, 11);
        assert_eq!(hunks[1].ours, vec!["o2"]);
        assert_eq!(hunks[1].theirs, vec!["t2"]);
        assert_eq!(hunks[1].after, vec!["after1", "after2"]);
        assert!(extract_conflict_hunks("bin", b"\xff\xfe").is_empty());

        // Exact Diff::file golden covering unchanged skip, text edit, mode-only, mode+edit, binary, and control-char path.
        let mut d = Diff::default();
        d.file("same.txt", Some((b"x\n".to_vec(), 0o100644)), Some((b"x\n".to_vec(), 0o100644)));
        d.file("edit.txt", Some((b"a\nb\n".to_vec(), 0o100644)), Some((b"a\nc\nd\n".to_vec(), 0o100644)));
        d.file("chmod.sh", Some((b"#!/bin/sh\n".to_vec(), 0o100644)), Some((b"#!/bin/sh\n".to_vec(), 0o100755)));
        d.file("both.sh", Some((b"old\n".to_vec(), 0o100644)), Some((b"new\n".to_vec(), 0o100755)));
        d.file("img.bin", Some((b"\x00\x01".to_vec(), 0o100644)), Some((b"\x00\x02".to_vec(), 0o100644)));
        d.file("bad\tname", None, Some((b"hi\n".to_vec(), 0o100644)));
        assert_eq!(d.files, 5);
        assert_eq!(d.stat, "edit.txt | +2 -1\nchmod.sh | +0 -0\nboth.sh | +1 -1\nimg.bin | Bin\n\"bad\\tname\" | +1 -0\n");
        assert!(d.ranges.contains("chmod.sh 2:mode\n"), "{}", d.ranges);
        assert!(d.ranges.contains("both.sh 3:mode 4@@ -1 +1 @@\n"), "{}", d.ranges);
        assert!(d.ranges.contains("img.bin 5:bin\n"), "{}", d.ranges);
        assert!(d.patch.contains("# mode 100644 -> 100755\n"));
        assert!(d.patch.contains("Binary files a/img.bin and b/img.bin differ\n"));
        assert!(d.patch.contains("--- a/\"bad\\tname\"\n+++ b/\"bad\\tname\"\n"));
        assert_eq!(d.id().len(), 16);
        assert!(unified_diff("u.txt", b"old\n", b"new\n").contains("-old\n+new\n"));
    }

    #[test]
    fn merge_preserves_crlf_and_mixed_line_endings() {
        // Clean disjoint merge of CRLF file must preserve CRLF on every line.
        let base = b"1\r\n2\r\n3\r\n4\r\n";
        let ours = b"1a\r\n2\r\n3\r\n4\r\n";
        let theirs = b"1\r\n2\r\n3\r\n4b\r\n";
        let clean = merge_3way(base, ours, theirs);
        assert!(!clean.has_conflicts);
        assert_eq!(clean.content, b"1a\r\n2\r\n3\r\n4b\r\n");

        // Conflicting CRLF merge keeps CRLF in lines and conflict markers, and hunks extract cleanly.
        let conflict = merge_3way(b"a\r\nb\r\n", b"a\r\nours\r\n", b"a\r\ntheirs\r\n");
        assert!(conflict.has_conflicts);
        assert_eq!(
            conflict.content,
            b"a\r\n<<<<<<< ours\r\nours\r\n||||||| base\r\nb\r\n=======\r\ntheirs\r\n>>>>>>> theirs\r\n"
        );
        assert!(contains_conflict_markers(&conflict.content));
        let hunks = extract_conflict_hunks("crlf.txt", &conflict.content);
        assert_eq!(hunks.len(), 1);
        assert_eq!(
            (hunks[0].ours.as_slice(), hunks[0].base.as_slice(), hunks[0].theirs.as_slice()),
            (["ours".to_string()].as_slice(), ["b".to_string()].as_slice(), ["theirs".to_string()].as_slice(),)
        );

        // Union merge on CRLF preserves CRLF.
        let (union_out, regions) = merge_3way_union(b"a\r\n", b"a\r\nours\r\n", b"a\r\ntheirs\r\n").expect("CRLF union merge");
        assert_eq!(regions, 1);
        assert_eq!(union_out, b"a\r\nours\r\ntheirs\r\n");

        // Mixed EOL file preserves untouched line endings verbatim.
        let mixed = merge_3way(b"a\r\nb\nc\r\n", b"A\r\nb\nc\r\n", b"a\r\nb\nC\r\n");
        assert!(!mixed.has_conflicts);
        assert_eq!(mixed.content, b"A\r\nb\nC\r\n");

        // Missing trailing newline at conflict / union boundary never glues markers or lines together.
        let no_nl = merge_3way(b"a\nb", b"a\nours", b"a\ntheirs");
        assert!(no_nl.has_conflicts);
        assert!(contains_conflict_markers(&no_nl.content));
        assert_eq!(no_nl.content, b"a\n<<<<<<< ours\nours\n||||||| base\nb\n=======\ntheirs\n>>>>>>> theirs\n");

        let (union_no_nl, regions) = merge_3way_union(b"a\n", b"a\nours", b"a\ntheirs").expect("no-nl union");
        assert_eq!(regions, 1);
        assert_eq!(union_no_nl, b"a\nours\ntheirs");
    }
}
