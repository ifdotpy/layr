//! Use the first-parent history of each frozen side, without querying reviews,
//! sibling lines or a remote. Look up all selected ranges in one walk per side.
use layr_api::{BlameAtRev, WhySpan};
use layr_core::Repo;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Instant;

#[derive(Serialize)]
pub(super) struct Location {
    path: String,
    base: Option<Span<Source>>,
    work: Option<Span<Source>>,
}

#[derive(Serialize)]
struct Span<T> {
    #[serde(flatten)]
    lines: WhySpan,
    #[serde(flatten)]
    detail: T,
}

#[derive(Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
enum Source {
    Worktree,
    Previous(History),
    Saved(History),
}

#[derive(Serialize)]
struct History {
    rev: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    origins: Vec<Span<Origin>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    origins_truncated: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unresolved: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    Unresolved(bool),
    Ambiguous(bool),
    #[serde(untagged)]
    Commit {
        oid: String,
        author: String,
        #[serde(flatten)]
        stamp: Option<Stamp>,
    },
}

#[derive(Serialize, Clone)]
struct Stamp {
    timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    utc: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    merge: bool,
}

#[derive(Default)]
pub(super) struct Stamps(HashMap<String, Option<Stamp>>);
impl Stamps {
    fn get(&mut self, repo: &Repo, oid: &str) -> Option<Stamp> {
        self.0
            .entry(oid.into())
            .or_insert_with(|| {
                let (timestamp, parents) = repo.get_commit(oid).ok()?.map(|c| (c.timestamp, c.parents.len())).or_else(|| {
                    let c = repo.pool.get_git_commit(&layr_objects::GitOid::from_hex(oid).ok()?).ok()?;
                    Some((c.timestamp, c.parents.len()))
                })?;
                let utc = jiff::Timestamp::from_second(timestamp).ok().map(|t| t.to_string());
                Some(Stamp { timestamp, merge: parents > 1, utc })
            })
            .clone()
    }
}

type Ranges = (Range<usize>, Range<usize>);

fn bounds(mut spans: impl Iterator<Item = Range<usize>>) -> Option<(usize, usize)> {
    let first = spans.find(|r| !r.is_empty())?;
    Some((first.start + 1, spans.filter(|r| !r.is_empty()).last().unwrap_or(first).end))
}

pub(super) struct FileHistory<'a> {
    pub local: Option<&'a Repo>,
    pub path: &'a str,
    pub base: Option<&'a str>,
    pub work: Option<&'a str>,
    pub deadline: Instant,
}

impl FileHistory<'_> {
    pub fn append(&self, ranges: Vec<Ranges>, old: &[String], new: &[String], stamps: &mut Stamps, out: &mut Vec<Location>) {
        // Repeated or moved text can align to a different copy in a two-tree
        // diff. Only a matching origin AND text in the base make it ambiguous.
        let old_text: HashSet<_> =
            if self.work.is_some() { old.iter().map(|s| s.trim_end_matches(['\r', '\n'])).collect() } else { HashSet::new() };
        let overlaps = !old_text.is_empty()
            && ranges
                .iter()
                .flat_map(|(_, span)| &new[span.clone()])
                .any(|line| old_text.contains(line.trim_end_matches(['\r', '\n'])));
        let read = |rev: Option<&str>, span| self.local?.blame_at_until(rev?, self.path, span, Some(self.deadline)).ok();
        // Give the selected work lines priority over a full base walk.
        let work = bounds(ranges.iter().map(|r| r.1.clone())).and_then(|b| read(self.work, Some(b)));
        let base = if overlaps {
            read(self.base, None)
        } else {
            bounds(ranges.iter().map(|r| r.0.clone())).and_then(|b| read(self.base, Some(b)))
        };
        let mut known = HashSet::new();
        let unknown = overlaps && base.as_ref().is_none_or(|b| b.truncated_reason.is_some());
        if overlaps
            && !unknown
            && let Some(base) = &base
        {
            known.extend(base.rows.iter().map(|r| (r.oid.as_str(), r.text.as_str())));
        }
        let mut side = |rev: Option<&str>, blame: Option<&BlameAtRev>, r: Range<usize>, current: bool| {
            if r.is_empty() {
                return None;
            }
            let lines = WhySpan { start_line: r.start + 1, end_line: r.end };
            let Some(rev) = rev else { return Some(Span { lines, detail: Source::Worktree }) };
            let mut history =
                History { rev: rev.into(), origins: Vec::new(), origins_truncated: false, unresolved: blame.is_none() };
            if let (Some(blame), Some(repo)) = (blame, self.local) {
                let start = lines.start_line - blame.rows[0].line;
                let rows = &blame.rows[start..start + r.len()];
                #[derive(PartialEq)]
                enum Key<'a> {
                    Unknown,
                    Shared,
                    Commit(&'a str),
                }
                let mut previous = None;
                for row in rows {
                    let key = if row.unresolved || (current && unknown && old_text.contains(row.text.as_str())) {
                        Key::Unknown
                    } else if current && known.contains(&(row.oid.as_str(), row.text.as_str())) {
                        Key::Shared
                    } else {
                        Key::Commit(&row.oid)
                    };
                    if previous.as_ref() == Some(&key) {
                        history.origins.last_mut().unwrap().lines.end_line = row.line;
                        continue;
                    }
                    if history.origins.len() == 4 {
                        history.origins_truncated = true;
                        break;
                    }
                    let detail = match key {
                        Key::Shared => Origin::Ambiguous(true),
                        Key::Unknown => Origin::Unresolved(true),
                        Key::Commit(oid) => {
                            Origin::Commit { oid: oid.into(), author: row.author.clone(), stamp: stamps.get(repo, oid) }
                        }
                    };
                    previous = Some(key);
                    history.origins.push(Span { lines: WhySpan { start_line: row.line, end_line: row.line }, detail });
                }
            }
            Some(Span { lines, detail: if current { Source::Saved(history) } else { Source::Previous(history) } })
        };
        for (a, b) in ranges {
            out.push(Location {
                path: self.path.into(),
                base: side(self.base, base.as_ref(), a, false),
                work: side(self.work, work.as_ref(), b, true),
            });
        }
    }
}
