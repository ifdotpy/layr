//! Materialize subsets of the original edit script. All coordinates refer to
//! the frozen endpoints, never to an intermediate (shortened) file.
use super::Series;
use super::origins::{FileHistory, Location, Stamps};
use anyhow::Result;
use layr_core::{Repo, run_delta::RunDelta};
use serde::Serialize;
use similar::{DiffTag, TextDiff};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Trial {
    pub paths: Vec<String>,
    pub contents: BTreeMap<String, Vec<u8>>,
}

struct Text {
    old: Vec<String>,
    new: Vec<String>,
    append_separator: Option<&'static str>,
}

struct File {
    path: String,
    text: Option<Text>,
}

struct Edit {
    file: usize,
    old: Range<usize>,
    new: Range<usize>,
}

#[derive(Default)]
pub(super) struct Plan {
    files: Vec<File>,
    edits: Vec<Edit>,
    pub hunks: Vec<Range<usize>>,
}

#[derive(Serialize, Default)]
pub(super) struct Evidence {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    whole_files: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<Location>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    locations_truncated: bool,
    #[serde(flatten)]
    patch: Option<Patch>,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Patch {
    Diff(String),
    DiffOmitted(bool),
}

impl Text {
    fn load(delta: &RunDelta<'_>, path: &str, remaining: &mut usize) -> Result<Option<Self>> {
        if *remaining == 0
            || !delta.can_edit(path)
            || path.chars().any(char::is_control)
            || path.trim() != path
            || path.contains('\\')
        {
            return Ok(None);
        }
        // Charge only admitted pairs, so a rejected second side cannot
        // deprive a later, smaller file of its text budget.
        let mut available = *remaining;
        let mut read = |current| -> Result<Option<Vec<String>>> {
            let Some(bytes) = delta.content(current, path)? else { return Ok(None) };
            if bytes.len() > available || bytes.contains(&0) {
                return Ok(None);
            }
            let Ok(text) = String::from_utf8(bytes) else { return Ok(None) };
            if text.lines().take(32_769).count() > 32_768 || text.lines().any(|l| l.contains('\r')) {
                return Ok(None);
            }
            available -= text.len();
            Ok(Some(text.split_inclusive('\n').map(str::to_owned).collect()))
        };
        let Some(old) = read(false)? else { return Ok(None) };
        let Some(new) = read(true)? else { return Ok(None) };
        *remaining = available;
        Ok(Some(Self { old, new, append_separator: None }))
    }

    fn apply(&self, edits: &[&Edit]) -> Option<Vec<u8>> {
        let mut output = Vec::new();
        let mut pos = 0;
        // Never concatenate two lines into a new one. When the old final line
        // is otherwise unchanged, its separator belongs to the first retained
        // append, whichever one survives reduction.
        let mut append = |line: &String| {
            if !output.is_empty() && output.last() != Some(&b'\n') {
                output.extend_from_slice(self.append_separator?.as_bytes());
            }
            output.extend_from_slice(line.as_bytes());
            Some(())
        };
        for edit in edits {
            self.old[pos..edit.old.start].iter().chain(&self.new[edit.new.clone()]).try_for_each(&mut append)?;
            pos = edit.old.end;
        }
        self.old[pos..].iter().try_for_each(append)?;
        Some(output)
    }
}

impl Plan {
    pub fn new(delta: &RunDelta<'_>, paths: &[String]) -> Result<Self> {
        let mut plan = Plan::default();
        let mut remaining = 2 * 1024 * 1024;
        for (file, path) in paths.iter().enumerate() {
            let mut text = Text::load(delta, path, &mut remaining)?;
            if let Some(t) = &mut text {
                let old: Vec<_> = t.old.iter().map(String::as_str).collect();
                let new: Vec<_> = t.new.iter().map(String::as_str).collect();
                let diff = TextDiff::configure().timeout(Duration::from_millis(100)).diff_slices(&old, &new);
                for hunk in diff.grouped_ops(3) {
                    let start = plan.edits.len();
                    for op in hunk.into_iter().filter(|op| op.tag() != DiffTag::Equal) {
                        let (mut a, mut b) = (op.old_range(), op.new_range());
                        if a.len() == 1
                            && a.end == old.len()
                            && b.len() > 1
                            && let Some(separator) =
                                ["\n", "\r\n"].into_iter().find(|eol| new[b.start].strip_suffix(eol) == Some(old[a.start]))
                        {
                            t.append_separator = Some(separator);
                            a.start += 1;
                            b.start += 1;
                        }
                        // Pair replacements by position. Extra lines are insertions/deletions.
                        for i in 0..a.len().max(b.len()) {
                            let line = |r: &Range<usize>| (r.start + i).min(r.end)..(r.start + i + 1).min(r.end);
                            plan.edits.push(Edit { file, old: line(&a), new: line(&b) });
                        }
                    }
                    if plan.edits.len() > start {
                        plan.hunks.push(start..plan.edits.len());
                    }
                }
            } else {
                let start = plan.edits.len();
                plan.edits.push(Edit { file, old: 0..0, new: 0..0 });
                plan.hunks.push(start..start + 1);
            }
            plan.files.push(File { path: path.clone(), text });
        }
        Ok(plan)
    }

    fn selected(&self, indices: &[usize]) -> Vec<Vec<&Edit>> {
        let mut selected = vec![vec![]; self.files.len()];
        for &idx in indices {
            let edit = &self.edits[idx];
            selected[edit.file].push(edit);
        }
        selected
    }

    pub fn trial(&self, indices: &[usize]) -> Option<Trial> {
        let mut trial = Trial::default();
        for (file, edits) in self.files.iter().zip(self.selected(indices)) {
            if edits.is_empty() {
                continue;
            }
            trial.paths.push(file.path.clone());
            if let Some(text) = &file.text {
                trial.contents.insert(file.path.clone(), text.apply(&edits)?);
            }
        }
        Some(trial)
    }

    pub fn describe(&self, series: &Series<'_>, indices: &[usize]) -> Evidence {
        const MAX_DIFF: usize = 16 * 1024;
        // A spare byte distinguishes an exact fit from overflow. A slice writer
        // advances on every write and stops formatting once the buffer fills.
        let mut patch = vec![0; MAX_DIFF + 1];
        let mut room = patch.as_mut_slice();
        let mut result = Evidence::default();
        let mut stamps = Stamps::default();
        // Open without the runner's read-through fetcher. A missing ancestor
        // must never trigger remote work just to annotate a result.
        let local = OnceCell::new();
        let deadline = Instant::now() + Duration::from_millis(500);
        for (file, edits) in self.files.iter().zip(self.selected(indices)) {
            if edits.is_empty() {
                continue;
            }
            let path = &file.path;
            let Some(t) = &file.text else {
                result.whole_files.push(path.clone());
                continue;
            };
            if !room.is_empty() {
                let before = t.old.concat();
                let bytes = t.apply(&edits).expect("confirmed trial");
                let after = std::str::from_utf8(&bytes).expect("complete UTF-8 lines");
                let diff = TextDiff::configure().timeout(Duration::from_millis(100)).diff_lines(&before, after);
                // Git can interpret a trailing date in a path as a timestamp.
                let sep = if path.contains(' ') { "\t" } else { "" };
                if diff
                    .unified_diff()
                    .context_radius(1)
                    .header(&format!("a/{path}{sep}"), &format!("b/{path}{sep}"))
                    .to_writer(&mut room)
                    .is_err()
                {
                    room = &mut [];
                }
            }
            let mut ranges = vec![];
            let mut selected = edits.into_iter().peekable();
            while let Some(edit) = selected.next() {
                if result.locations.len() + ranges.len() >= 8 {
                    result.locations_truncated = true;
                    break;
                }
                let (mut old, mut new) = (edit.old.clone(), edit.new.clone());
                while let Some(next) = selected.next_if(|e| e.old.start == old.end && e.new.start == new.end) {
                    old.end = next.old.end;
                    new.end = next.new.end;
                }
                ranges.push((old, new));
            }
            if !ranges.is_empty() {
                FileHistory {
                    local: local.get_or_init(|| Repo::open(&series.repo.home, &series.repo.project).ok()).as_ref(),
                    path,
                    base: series.delta.revision(false, path),
                    work: series.delta.revision(true, path),
                    deadline,
                }
                .append(ranges, &t.old, &t.new, &mut stamps, &mut result.locations);
            }
        }
        if !result.locations.is_empty() {
            result.patch = Some(if room.is_empty() {
                Patch::DiffOmitted(true)
            } else {
                let used = MAX_DIFF + 1 - room.len();
                patch.truncate(used);
                Patch::Diff(String::from_utf8(patch).expect("UTF-8 diff"))
            });
        }
        result
    }
}
