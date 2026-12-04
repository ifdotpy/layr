//! First-class 3-way merge and structured conflicts stored directly in commits (ADR-0004).

use serde::{Deserialize, Serialize};
use similar::TextDiff;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub content: Vec<u8>,
    pub has_conflicts: bool,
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
        return MergeOutcome { content: ours.to_vec(), has_conflicts: false };
    }
    if ours == base {
        return MergeOutcome { content: theirs.to_vec(), has_conflicts: false };
    }
    if theirs == base {
        return MergeOutcome { content: ours.to_vec(), has_conflicts: false };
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
        return MergeOutcome { content: marker, has_conflicts: true };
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
    MergeOutcome { content: joined.into_bytes(), has_conflicts }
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
