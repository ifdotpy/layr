//! Compare machine-readable rustc diagnostics as a multiset. The full log
//! stays available by ID. Missing diagnostics may simply be masked by a parse error.
use crate::{Output, syntax};
use anyhow::Result;
use layr_core::run_delta::RunDelta;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Site {
    path: String,
    line: usize,
    column: usize,
    code: String,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Error {
    site: Site,
    message: String,
    source: String,
    end: usize,
}

#[derive(Serialize)]
struct Detail {
    #[serde(flatten)]
    site: Site,
    message: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    help: Option<String>,
}
#[derive(Serialize)]
struct Match {
    #[serde(flatten)]
    site: Site,
    base_line: usize,
}

#[derive(Serialize)]
struct Unclassified {
    base: usize,
    current: usize,
}

#[derive(Serialize)]
pub struct Diagnostics {
    new_count: usize,
    existing_count: usize,
    not_seen_count: usize,
    new: Vec<Detail>,
    existing: Vec<Match>,
    not_seen: Vec<Site>,
    unclassified: Unclassified,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<&'static str>,
}

// Decode only fields used to identify an error. The same "message" field
// carries text for rustc and an entire diagnostic for Cargo.
#[derive(Deserialize)]
struct Event<'a> {
    reason: Option<String>,
    #[serde(rename = "$message_type")]
    kind: Option<String>,
    success: Option<bool>,
    manifest_path: Option<String>,
    #[serde(borrow)]
    message: Option<&'a serde_json::value::RawValue>,
}
#[derive(Deserialize)]
struct Diagnostic {
    level: String,
    code: Option<Code>,
    message: String,
    spans: Vec<Span>,
    children: Vec<Child>,
}
#[derive(Deserialize)]
struct Code {
    code: String,
}
#[derive(Deserialize)]
struct Child {
    level: String,
    message: String,
}
#[derive(Deserialize)]
struct Text {
    text: String,
}
#[derive(Deserialize)]
struct Span {
    is_primary: bool,
    file_name: String,
    line_start: usize,
    line_end: usize,
    column_start: usize,
    column_end: usize,
    text: Vec<Text>,
    expansion: Option<serde::de::IgnoredAny>,
}

impl Diagnostic {
    fn error(self) -> Option<(Error, Option<String>)> {
        let mut primary = self.spans.into_iter().filter(|s| s.is_primary);
        let s = primary.next()?;
        if primary.next().is_some()
            || s.line_start == 0
            || s.line_start != s.line_end
            || s.column_start == 0
            || s.column_end < s.column_start
            || s.expansion.is_some()
        {
            return None;
        }
        let error = Error {
            site: Site {
                path: s.file_name,
                line: s.line_start,
                column: s.column_start,
                code: self.code.map(|c| c.code).unwrap_or_default(),
            },
            end: s.column_end,
            source: s.text.into_iter().next()?.text,
            message: self.message,
        };
        let help = self.children.into_iter().find(|c| c.level == "help").map(|c| c.message);
        Some((error, help))
    }
}

fn parse(delta: &RunDelta, sample: &Output, current: bool) -> (Vec<(Error, Option<String>)>, usize) {
    let mut errors = vec![];
    let (mut unknown, mut other_output, mut summaries) = (0, 0, 0);
    let mut finished = false;
    for line in sample.log.lines().map(str::trim).filter(|s| !s.is_empty()) {
        // Cargo interleaves progress lines with JSON. A malformed record
        // must never disappear just because Cargo reports completion.
        if !line.starts_with('{') && serde_json::from_str::<serde::de::IgnoredAny>(line).is_err() {
            other_output += 1;
            continue;
        }
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            unknown += 1;
            continue;
        };
        let payload = match (event.reason.as_deref(), event.kind.as_deref()) {
            (Some("compiler-message"), None) => event.message.map(|m| m.get()),
            (None, Some("diagnostic")) => Some(line),
            (Some("build-finished"), None) if event.success == Some(sample.code == 0) => {
                finished = true;
                continue;
            }
            (Some("compiler-artifact" | "build-script-executed"), None) => continue,
            _ => None,
        };
        let Some(item) = payload.and_then(|s| serde_json::from_str::<Diagnostic>(s).ok()) else {
            unknown += 1;
            continue;
        };
        match item.level.as_str() {
            "error" if item.code.is_none() && item.spans.is_empty() && item.children.is_empty() => summaries += 1,
            "error" => {
                let Some((mut e, help)) = item.error() else {
                    unknown += 1;
                    continue;
                };
                let Some(path) = source_path(delta, &e, &sample.id, current, event.manifest_path.as_deref()) else {
                    unknown += 1;
                    continue;
                };
                e.site.path = path;
                errors.push((e, help));
            }
            "warning" | "note" | "failure-note" | "help" => (),
            _ => unknown += 1,
        }
    }
    // Only ignore Cargo's human progress stream alongside a matching JSON completion event.
    if !finished {
        unknown += other_output;
    }
    if errors.is_empty() {
        unknown += summaries;
    }
    if sample.code != 0 && errors.is_empty() {
        unknown = unknown.max(1);
    }
    (errors, unknown)
}

enum Origins {
    Identity(usize),
    Changed(HashMap<usize, usize>),
}
impl Origins {
    fn prior(&self, line: usize) -> Option<usize> {
        match self {
            Self::Identity(n) => (line <= *n).then_some(line),
            Self::Changed(map) => map.get(&line).copied(),
        }
    }
}

fn origins(delta: &RunDelta, path: &str) -> Result<Origins> {
    let Some(before) = delta.content(false, path)? else { return Ok(Origins::Identity(0)) };
    let Ok(before) = std::str::from_utf8(&before) else { return Ok(Origins::Identity(0)) };
    if delta.same_content(path) {
        return Ok(Origins::Identity(before.lines().count()));
    }
    let Some(after) = delta.content(true, path)? else { return Ok(Origins::Identity(0)) };
    let Ok(after) = std::str::from_utf8(&after) else { return Ok(Origins::Identity(0)) };
    // proc_macro2 keeps source maps in thread-local storage. Bound their
    // lifetime even when a long-lived MCP server compares many large files.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn_scoped(scope, || syntax::origins(before, after))?
            .join()
            .map_err(|_| anyhow::anyhow!("source comparison failed"))
    })
    .map(Origins::Changed)
}

pub fn compare(delta: &RunDelta, base: &Output, current: &Output) -> Result<Diagnostics> {
    let (a, unknown_a) = parse(delta, base, false);
    let (b, unknown_b) = parse(delta, current, true);
    let (before, after) = (a.len(), b.len());
    let mut remaining = BTreeMap::new();
    for (error, _) in a {
        *remaining.entry(error).or_insert(0usize) += 1;
    }
    let mut locations = HashMap::new();
    let mut new = vec![];
    let mut existing = vec![];
    let mut existing_count = 0;
    for (mut error, help) in b {
        let path = &error.site.path;
        if !locations.contains_key(path) {
            locations.insert(path.clone(), origins(delta, path)?);
        }
        let line = error.site.line;
        if let Some(base_line) = locations[path].prior(line) {
            error.site.line = base_line;
            let matched = remaining.get_mut(&error).filter(|n| **n > 0);
            error.site.line = line;
            if let Some(n) = matched {
                *n -= 1;
                existing_count += 1;
                if existing.len() < 12 {
                    existing.push(Match { site: error.site, base_line });
                }
                continue;
            }
        }
        if new.len() < 30 {
            new.push(Detail {
                site: error.site,
                message: error.message.chars().take(500).collect(),
                source: error.source.chars().take(250).collect(),
                help: help.map(|s| s.chars().take(250).collect()),
            });
        }
    }
    let not_seen = remaining.into_iter().flat_map(|(e, n)| std::iter::repeat_n(e.site, n)).take(12).collect();
    Ok(Diagnostics {
        new_count: after - existing_count,
        existing_count,
        not_seen_count: before - existing_count,
        new,
        existing,
        not_seen,
        unclassified: Unclassified { base: unknown_a, current: unknown_b },
        matched_by: (existing_count > 0).then_some("Same path, source, code, message and columns."),
        warning: (unknown_a + unknown_b > 0).then_some("Partial rustc comparison. Read both logs by ID."),
    })
}

/// Resolve against pinned repository keys. Compiler paths use native separators.
fn source_path(delta: &RunDelta, error: &Error, run: &str, current: bool, manifest: Option<&str>) -> Option<String> {
    let reported = &error.site.path;
    let path = delta.relative(reported, run)?;
    let key = |p: &Path| p.iter().map(|s| s.to_str()).collect::<Option<Vec<_>>>().map(|v| v.join("/"));
    if Path::new(reported).is_absolute() {
        let key = key(path)?;
        return delta.contains(current, &key).then_some(key);
    }
    // Cargo may use either package-relative or workspace-relative paths.
    // Never attribute a generated source to a file in a different package.
    if let Some(manifest) = manifest {
        let package = delta.relative(manifest, run)?.parent()?;
        let candidates = package
            .ancestors()
            .map(|p| p.join(path))
            .filter(|p| p.starts_with(package))
            .filter_map(|p| key(&p))
            .filter(|p| delta.contains(current, p));
        unique(delta, current, error, candidates)
    } else {
        unique(delta, current, error, delta.files(current).filter(|p| Path::new(p).ends_with(path)).map(str::to_owned))
    }
}

fn unique(delta: &RunDelta, current: bool, error: &Error, mut candidates: impl Iterator<Item = String>) -> Option<String> {
    let first = candidates.next()?;
    let Some(second) = candidates.next() else { return Some(first) };
    let mut found = None;
    for key in [first, second].into_iter().chain(candidates) {
        let Some(bytes) = delta.content(current, &key).ok()? else { continue };
        let Ok(text) = std::str::from_utf8(&bytes) else { continue };
        if text.lines().nth(error.site.line - 1) == Some(error.source.as_str()) && found.replace(key).is_some() {
            return None;
        }
    }
    found
}
