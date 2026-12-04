//! Commands that change or report the working content of a line: status, add, rm, mv, apply,
//! commit, restore, reset, stash, clean.

use super::{exit, here, matches, Here};
use crate::args::{parse, Spec};
use crate::changes::{self, EntryChange};
use crate::ctx::Ctx;
use crate::diff;
use crate::fsutil;
use crate::ids;
use crate::model::{Conflict, ConflictDetails, ConflictKind, Line, StateKind};
use crate::radar::Overlap;
use crate::repo::{conflict_open, skip_path, snap, Repo, Snap, Status, Temp};
use crate::revs;
use crate::store::{LineLeaseSet, LockedProject};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn xy(c: &EntryChange) -> char {
    match c {
        EntryChange::Add { .. } => 'A',
        EntryChange::Remove { .. } => 'D',
        EntryChange::Rename { .. } => 'R',
        EntryChange::ReplaceType { .. } => 'T',
        EntryChange::Modify { .. } => 'M',
    }
}

fn conflict_code(details: &ConflictDetails) -> &'static str {
    match details {
        ConflictDetails::Known { kind: ConflictKind::AddAdd, .. } => "AA",
        ConflictDetails::Known { kind: ConflictKind::ModifyDelete, .. } => "UD",
        ConflictDetails::Known { kind: ConflictKind::DeleteModify, .. } => "DU",
        ConflictDetails::Known { kind: ConflictKind::RenameDelete, .. } => "AU",
        _ => "UU",
    }
}

/// The status that `layr status` shows: the comparison of the working folder, minus the files of
/// quiet overlays. `filtered` is true for a view that shows only the caller's layers. Without
/// `renames`, staged moves are split before the quiet files are left out, which tests each path.
fn shown_status(ctx: &Ctx, h: &Here, line: &Line, filtered: bool, renames: bool) -> Result<Status> {
    let mut st = {
        let _t = crate::trace::span("status compare");
        if filtered {
            h.repo.snapshot_status(ctx, line)?
        } else {
            // The comparison runs without the store lock, as on Linux: it can last many seconds
            // and the saved status is published by an atomic rename. A save, add or reset that
            // swaps the staging folder meanwhile makes it fail; then it runs again under the lock.
            match h.repo.status_report(line) {
                Ok(st) => st,
                Err(_) => {
                    let _lock = h.repo.p.lock_maintenance()?;
                    let line = h.repo.line(&line.id)?;
                    h.repo.status_report(&line)?
                }
            }
        }
    };
    if !renames {
        st.split_renames();
    }
    // The files of quiet overlays are not shown (docs/cache-overlays.md, section 4.1).
    let quiet = {
        let _t = crate::trace::span("status quiet paths");
        h.repo.quiet_paths(line)?
    };
    st.drop_paths(&quiet);
    Ok(st)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusOverlaps {
    Include,
    Skip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusIgnored {
    Include,
    Omit,
}

struct StatusOptions {
    overlaps: StatusOverlaps,
    ignored: StatusIgnored,
}

#[derive(serde::Serialize)]
struct StatusChange<'a> {
    old_path: Option<&'a str>,
    path: &'a str,
    status: char,
}

impl<'a> From<&'a EntryChange> for StatusChange<'a> {
    fn from(c: &'a EntryChange) -> Self {
        Self { path: c.path(), old_path: c.old_path().map(String::as_str), status: xy(c) }
    }
}

#[derive(serde::Serialize)]
struct StatusConflict<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    base: Option<&'a str>,
    kind: std::borrow::Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ours: Option<&'a str>,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    theirs: Option<&'a str>,
}

impl<'a> From<&'a Conflict> for StatusConflict<'a> {
    fn from(c: &'a Conflict) -> Self {
        let [base, ours, theirs] = c.sides();
        Self { base, kind: c.kind(), ours, path: &c.path, theirs }
    }
}

#[derive(serde::Serialize)]
struct StatusOverlap<'a> {
    changed_at: i64,
    line: &'a str,
    owner: u32,
    path: &'a str,
}

impl<'a> From<&'a Overlap> for StatusOverlap<'a> {
    fn from(o: &'a Overlap) -> Self {
        Self { changed_at: o.changed_at, line: &o.line, owner: o.owner, path: &o.path }
    }
}

// Keep all DTO fields in alphabetical order to preserve the former json! map's byte order.
#[derive(serde::Serialize)]
struct StatusJson<'a> {
    conflicts: Vec<StatusConflict<'a>>,
    head: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ignored: Option<Vec<&'a String>>,
    line: &'a str,
    /// The id of `line` (a name): JSON of other commands names lines by id.
    line_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    overlaps: Option<Vec<StatusOverlap<'a>>>,
    staged: Vec<StatusChange<'a>>,
    unstaged: Vec<StatusChange<'a>>,
    untracked: Vec<&'a String>,
}

impl<'a> StatusJson<'a> {
    fn new(line: &'a Line, st: &'a Status, specs: &[String], overlaps: &'a [Overlap], options: &StatusOptions) -> Self {
        Self {
            line: &line.name,
            line_id: &line.id,
            head: &line.head,
            staged: st.staged.iter().filter(|c| matches(specs, c.path())).map(StatusChange::from).collect(),
            unstaged: st.unstaged.iter().filter(|c| matches(specs, c.path())).map(StatusChange::from).collect(),
            untracked: st.untracked.iter().filter(|p| matches(specs, p)).collect(),
            // Ignore classification is shared with the other status entries. Keep it intact;
            // the opt-out avoids constructing and serializing its output list.
            ignored: (options.ignored == StatusIgnored::Include)
                .then(|| st.ignored.iter().filter(|p| matches(specs, p)).collect()),
            conflicts: st.conflicts.iter().filter(|c| matches(specs, &c.path)).map(StatusConflict::from).collect(),
            overlaps: (options.overlaps == StatusOverlaps::Include).then(|| overlaps.iter().map(StatusOverlap::from).collect()),
        }
    }
}

/// A line with no work of its own: its folder has no change, and its head is a state of `main`.
/// Its overlaps would be the changes of `main` against the other lines, not its own: `status`
/// does not look for them.
fn no_own_work(repo: &crate::repo::Repo, line: &crate::model::Line, st: &crate::repo::Status) -> Result<bool> {
    if !(st.staged.is_empty() && st.unstaged.is_empty() && st.untracked.is_empty() && st.conflicts.is_empty()) {
        return Ok(false);
    }
    let Some(main) = repo.p.db.line_by_name("main")? else { return Ok(false) };
    Ok(line.head == main.head || repo.is_ancestor(&line.head, &main.head)?)
}

pub fn status(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .flag("-s|--short")
        .flag("-b|--branch")
        .optional("--porcelain")
        .optional("-u|--untracked-files")
        .optional("--ignored")
        .flag("-z")
        .flag("--long")
        .flag("-v|--verbose")
        .flag("--no-renames")
        .flag("--no-overlaps")
        .flag("--no-ignored")
        .flag("--json");
    let a = parse(&spec, args)?;
    let options = StatusOptions {
        overlaps: if a.has("--no-overlaps") { StatusOverlaps::Skip } else { StatusOverlaps::Include },
        ignored: if a.has("--no-ignored") { StatusIgnored::Omit } else { StatusIgnored::Include },
    };
    let h = here(ctx)?;
    // The comparison and the overlap pass read states of this project through one object store handle.
    let _objects = crate::objstore::share(&h.repo.p);
    let line = h.line()?.clone();
    #[cfg(target_os = "macos")]
    let line = h.repo.line(&line.id)?;
    // Every virtual-line change is included in the next save.
    let view = crate::views::of(&h.repo, &line);
    let filtered = if view.is_some() { None } else { h.repo.filtered_view(ctx, &line)? };
    let specs = h.specs(&a.rest())?;
    let st = match &view {
        Some(v) => {
            let mut st = crate::views::status(&h.repo, &line, v)?;
            if a.has("--no-renames") {
                st.split_renames();
            }
            st
        }
        None => shown_status(ctx, &h, &line, filtered.is_some(), !a.has("--no-renames"))?,
    };
    // As in git, `-z` alone selects the machine-readable short format.
    let porcelain = a.has("--porcelain");
    let short = a.has("-s") || porcelain || (a.has("-z") && !a.has("--long"));
    let overlaps = if options.overlaps == StatusOverlaps::Include
        && view.is_none()
        && filtered.is_none()
        && (a.has("--json") || !short)
        && h.repo.p.config_bool("status.overlaps", true)
    {
        let _t = crate::trace::span("status overlaps");
        let skip_shared = no_own_work(&h.repo, &line, &st)?;
        // The paths that differ from the head are in the status: the radar compares only them.
        let mut local = crate::changes::Selection::default();
        for c in st.staged.iter().chain(&st.unstaged) {
            local.entries.insert(c.path().clone());
            local.entries.extend(c.old_path().cloned());
        }
        local.entries.extend(st.untracked.iter().chain(&st.untracked_dirs).cloned());
        h.repo
            .overlaps_with(ctx, &line, Some(local), skip_shared)?
            .into_iter()
            .filter(|o| matches(&specs, &o.path))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if a.has("--json") {
        let output = StatusJson::new(&line, &st, &specs, &overlaps, &options);
        outln!(ctx, "{}", serde_json::to_string(&output)?);
        return Ok(0);
    }
    let untracked_mode = a.get("-u").map(|s| if s.is_empty() { "all" } else { s }).unwrap_or("normal").to_string();
    let show_ignored = options.ignored == StatusIgnored::Include && a.has("--ignored");
    let nul = a.has("-z");
    let end = if nul { "\0" } else { "\n" };
    let path_of = |p: &str| -> String {
        if porcelain || nul {
            p.to_string()
        } else {
            h.rel(p)
        }
    };
    let conflicted: BTreeSet<String> = st.conflicts.iter().map(|c| c.path.clone()).collect();

    if short {
        if a.has("-b") {
            out!(ctx, "## {}{}", line.name, end);
        }
        let mut rows: BTreeMap<String, (char, char, Option<String>)> = BTreeMap::new();
        for c in &st.staged {
            if !matches(&specs, c.path()) {
                continue;
            }
            rows.insert(c.path().clone(), (xy(c), ' ', c.old_path().cloned()));
        }
        for c in &st.unstaged {
            if !matches(&specs, c.path()) {
                continue;
            }
            let e = rows.entry(c.path().clone()).or_insert((' ', ' ', None));
            e.1 = xy(c);
        }
        for c in &st.conflicts {
            if !matches(&specs, &c.path) {
                continue;
            }
            let code = conflict_code(&c.details);
            let b = code.as_bytes();
            rows.insert(c.path.clone(), (b[0] as char, b[1] as char, None));
        }
        for (p, (x, y, from)) in &rows {
            match from {
                Some(f) if nul => out!(ctx, "{x}{y} {}\0{}\0", path_of(p), path_of(f)),
                Some(f) => out!(ctx, "{x}{y} {} -> {}\n", path_of(f), path_of(p)),
                None => out!(ctx, "{x}{y} {}{}", path_of(p), end),
            }
        }
        if untracked_mode != "no" {
            for u in untracked_list(&st, &untracked_mode) {
                if matches(&specs, u.trim_end_matches('/')) {
                    out!(ctx, "?? {}{}", path_of(&u), end);
                }
            }
        }
        if show_ignored {
            for i in &st.ignored {
                if matches(&specs, i) {
                    out!(ctx, "!! {}{}", path_of(i), end);
                }
            }
        }
        return Ok(0);
    }

    outln!(ctx, "On line {}", line.name);
    if let Some(s) = super::followcmd::status_line(&h.repo, &line)? {
        outln!(ctx, "{s}");
    }
    // The view of the folder and the state of the patches of each overlay of its path (docs/overlays.md section 1).
    // Only a reader of every overlay of the path sees this: the text names the overlays and their paths. For
    // another caller the output is the one of a line that shows `main`, byte for byte, so a hidden overlay
    // leaves no trace (t39).
    let mut reads_view = true;
    for l in h.repo.layers(&line)? {
        if !h.repo.reads_overlay(&l.overlay, ctx.caller.uid, ctx.caller.gid).unwrap_or(false) {
            reads_view = false;
        }
    }
    if let Some(top) = h.repo.line_view_top(&line)?.filter(|_| reads_view) {
        outln!(ctx, "Named saves go to overlay {top} (layr save -m <message> --to main writes main)");
        for r in h.repo.patch_report(&line)? {
            for line in r.lines() {
                outln!(ctx, "  {line}");
            }
        }
        outln!(ctx);
    }
    if !overlaps.is_empty() {
        outln!(ctx, "Overlaps with other live lines:");
        for overlap in &overlaps {
            outln!(
                ctx,
                "\t{} ({}, owner {}, changed_at {})",
                h.rel(&overlap.path),
                overlap.line,
                overlap.owner,
                overlap.changed_at
            );
        }
        outln!(ctx);
    }
    let head = h.repo.state(&line.head)?;
    if !head.conflicts.is_empty() && !st.conflicts.is_empty() {
        outln!(ctx, "You have unmerged paths.\n  (fix conflicts and run \"layr save -m <message>\")\n");
    }
    let staged: Vec<&EntryChange> =
        st.staged.iter().filter(|c| matches(&specs, c.path()) && !conflicted.contains(c.path())).collect();
    let unstaged: Vec<&EntryChange> =
        st.unstaged.iter().filter(|c| matches(&specs, c.path()) && !conflicted.contains(c.path())).collect();
    let untracked: Vec<String> = if untracked_mode == "no" {
        vec![]
    } else {
        untracked_list(&st, &untracked_mode).into_iter().filter(|u| matches(&specs, u.trim_end_matches('/'))).collect()
    };
    let label = |c: &EntryChange| -> String {
        match xy(c) {
            'A' => format!("new file:   {}", h.rel(c.path())),
            'D' => format!("deleted:    {}", h.rel(c.path())),
            'R' => format!("renamed:    {} -> {}", h.rel(c.old_path().map(String::as_str).unwrap_or("")), h.rel(c.path())),
            'T' => format!("typechange: {}", h.rel(c.path())),
            _ => format!("modified:   {}", h.rel(c.path())),
        }
    };
    if !staged.is_empty() {
        outln!(ctx, "Changes to be saved:\n  (use \"layr restore --staged <file>...\" to unstage)");
        for c in &staged {
            outln!(ctx, "\t{}", label(c));
        }
        outln!(ctx);
    }
    let moves: Vec<(String, String)> = h.repo.pending_moves(&line).into_iter().filter(|(p, _)| matches(&specs, p)).collect();
    if !moves.is_empty() {
        outln!(ctx, "Moves to overlays (the next state):");
        for (p, o) in &moves {
            outln!(ctx, "\t{o}: {}", h.rel(p));
        }
        outln!(ctx);
    }
    if !st.conflicts.is_empty() {
        outln!(ctx, "Unmerged paths:\n  (fix the files, then \"layr add <file>...\" and \"layr save -m <message>\")");
        for c in &st.conflicts {
            if matches(&specs, &c.path) {
                let what = match &c.details {
                    ConflictDetails::Known { kind: ConflictKind::Content, .. } => "both modified:",
                    ConflictDetails::Known { kind: ConflictKind::AddAdd, .. } => "both added:   ",
                    ConflictDetails::Known { kind: ConflictKind::ModifyDelete, .. } => "deleted by them:",
                    ConflictDetails::Known { kind: ConflictKind::DeleteModify, .. } => "deleted by us:",
                    _ => "conflict:     ",
                };
                outln!(ctx, "\t{what}   {} ({})", h.rel(&c.path), c.kind());
            }
        }
        outln!(ctx);
    }
    if !unstaged.is_empty() {
        outln!(ctx, "Changes not staged for a state:\n  (use \"layr add <file>...\" to update what will be saved)\n  (use \"layr restore <file>...\" to discard changes in working directory)");
        for c in &unstaged {
            outln!(ctx, "\t{}", label(c));
        }
        outln!(ctx);
    }
    if !untracked.is_empty() {
        outln!(ctx, "Untracked files:\n  (use \"layr add <file>...\" to include in what will be saved)");
        for u in &untracked {
            outln!(ctx, "\t{}", h.rel(u));
        }
        outln!(ctx);
    }
    if show_ignored && !st.ignored.is_empty() {
        outln!(ctx, "Ignored files:");
        for i in &st.ignored {
            outln!(ctx, "\t{}", h.rel(i));
        }
        outln!(ctx);
    }
    if staged.is_empty() {
        if !unstaged.is_empty() {
            outln!(ctx, "no changes added to a state (use \"layr add\" and/or \"layr save -a -m <message>\")");
        } else if !untracked.is_empty() {
            outln!(ctx, "nothing added to a state but untracked files present (use \"layr add\" to track)");
        } else if st.conflicts.is_empty() {
            outln!(ctx, "nothing to save, working tree clean");
        }
    }
    Ok(0)
}

fn untracked_list(st: &Status, mode: &str) -> Vec<String> {
    if mode == "all" {
        return st.untracked.clone();
    }
    st.untracked_grouped()
}

/// Lock the line and the project and save the working content (snapshot rule 2). For the commands
/// whose records are written under the project lock they hold: stash, clean, rm and mv.
pub fn begin_change<'p>(ctx: &Ctx, repo: &'p Repo<'p>, line: &Line) -> Result<(LockedProject<'p>, Option<String>)> {
    let (line_lock, project_lock, w) = begin(ctx, repo, line, crate::repo::LineOp::Direct)?;
    drop(line_lock);
    Ok((project_lock, w))
}

fn begin<'p>(
    ctx: &Ctx,
    repo: &'p Repo<'p>,
    line: &Line,
    op: crate::repo::LineOp,
) -> Result<(LineLeaseSet, LockedProject<'p>, Option<String>)> {
    repo.authorize_line(ctx, line, op)?;
    let line_lock = repo.line_lock(line)?;
    let line = repo.line(&line.id)?;
    repo.authorize_line(ctx, &line, op)?;
    let (project_lock, w) = repo.save_working(ctx, &line, &line_lock, "before a layr command")?;
    Ok((line_lock, project_lock, w))
}

/// For commands that write the working folder or move the line head, hold the line lease for the
/// whole command and the project lock only for publication of the automatic working snapshot.
pub fn begin_line(ctx: &Ctx, repo: &Repo, line: &Line, op: crate::repo::LineOp) -> Result<(LineLeaseSet, Option<String>)> {
    let (line_lock, project_lock, w) = begin(ctx, repo, line, op)?;
    drop(project_lock);
    Ok((line_lock, w))
}

/// Stage paths: move them from the working snapshot (a private copy of this command) into the
/// staging line. A file that moved
/// in the working folder (same inode number) is moved in the staging line too, so states keep
/// the inode and btrfs reports the move.
pub fn stage_paths(repo: &Repo, line: &Line, scan: &Path, paths: &BTreeSet<String>) -> Result<()> {
    let stage = repo.ensure_stage(line)?;
    let index = repo.stage_tree(line, &stage)?;
    if let Some(layered) = index.layered_storage() {
        let working = Snap::native(&repo.working(line));
        let linked = paths
            .iter()
            .map(|path| layr_fs_core::TreeRead::metadata(&working, &layr_fs_core::RelDir::from_bytes(path.as_bytes())?))
            .collect::<layr_fs_core::Result<Vec<_>>>()?
            .iter()
            .flatten()
            .any(|entry| entry.link.is_some_and(|link| link.count > 1));
        if !linked && !paths.iter().any(|path| fsutil::lmeta(scan, path).is_some_and(|metadata| metadata.is_dir())) {
            return layered.stage_entries(scan, paths, repo.own(line));
        }
        return stage_into(repo, line, &repo.ensure_full_stage(line)?, scan, paths);
    }
    stage_into(repo, line, &stage, scan, paths)
}

/// `stage_paths` into a given copy of the index.
fn stage_into(repo: &Repo, line: &Line, stage: &Path, scan: &Path, paths: &BTreeSet<String>) -> Result<()> {
    let stage = stage.to_path_buf();
    let own = repo.own(line);
    let mut gone: std::collections::HashMap<Vec<u8>, String> = std::collections::HashMap::new();
    for p in paths {
        if fsutil::lmeta(scan, p).is_none() {
            if let Some(m) = fsutil::lmeta(&stage, p) {
                if m.is_file() || m.ftype == fsutil::FType::Symlink {
                    gone.insert(crate::fs::host().namespace.file_identity(&stage.join(p))?, p.clone());
                }
            }
        }
    }
    for p in paths {
        if let (Some(_), None) = (fsutil::lmeta(scan, p), fsutil::lmeta(&stage, p)) {
            if let Some(from) = gone.remove(&crate::fs::host().namespace.file_identity(&scan.join(p))?) {
                let t = crate::tree::Tree::open(&stage)?;
                t.mkdirs_for(p, own)?;
                t.rename(&from, p)?;
            }
        }
    }
    // Removals first: on a volume that ignores case, a case-only rename (c.txt to C.txt) would
    // otherwise write the new name while the old one is still in the stage.
    for p in paths {
        if fsutil::lmeta(scan, p).is_none() && fsutil::lmeta(&stage, p).is_some() {
            fsutil::remove_entry(&stage, p)?;
            prune_empty(&stage, p);
        }
    }
    let mut first_link: std::collections::HashMap<(u64, u64), String> = std::collections::HashMap::new();
    for p in paths {
        if fsutil::lmeta(scan, p).is_some() {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(fsutil::safe_join(scan, p)?)?;
            if metadata.is_file() && metadata.nlink() > 1 {
                let key = (metadata.dev(), metadata.ino());
                if let Some(first) = first_link.get(&key) {
                    let tree = crate::tree::Tree::open(&stage)?;
                    tree.replace_hard_link(first, p)?;
                    continue;
                }
                first_link.insert(key, p.clone());
            }
            fsutil::copy_index_entry(scan, p, &stage, p, own)?;
        } else if fsutil::lmeta(&stage, p).is_some() {
            fsutil::remove_entry(&stage, p)?;
            prune_empty(&stage, p);
        }
    }
    Ok(())
}

/// Include the tracked names of changed hard-linked files in `save -a`.
#[cfg(target_os = "linux")]
fn include_linked_tracked(
    scan: &Path,
    index: &(impl fsutil::Src + ?Sized),
    paths: &mut BTreeSet<String>,
    quiet: &BTreeSet<String>,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut keys = std::collections::HashSet::new();
    for p in paths.iter() {
        let path = fsutil::safe_join(scan, p)?;
        if let Ok(m) = std::fs::symlink_metadata(path) {
            if m.is_file() && m.nlink() > 1 {
                keys.insert((m.dev(), m.ino()));
            }
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    let dev = std::fs::symlink_metadata(scan)?.dev();
    let mut dirs = vec![std::path::PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(scan.join(&dir))? {
            let entry = entry?;
            let rel = dir.join(entry.file_name());
            if rel.to_str().is_some_and(|p| skip_path(p) || quiet.contains(p)) {
                continue;
            }
            let metadata = std::fs::symlink_metadata(entry.path())?;
            if metadata.dev() != dev {
                continue;
            }
            if metadata.is_dir() {
                if crate::fs::host().namespace.managed(&entry.path()) {
                    continue;
                }
                dirs.push(rel);
            } else if metadata.is_file() && keys.contains(&(metadata.dev(), metadata.ino())) {
                let rel = rel.to_str().ok_or_else(|| anyhow::anyhow!("a hard link has a non-UTF-8 path"))?;
                if fsutil::lmeta(index, rel).is_some() {
                    paths.insert(rel.to_string());
                }
            }
        }
    }
    Ok(())
}

/// Remove parent folders that became empty (states hold files, as git trees do).
fn prune_empty(root: &Path, rel: &str) {
    if let Ok(t) = crate::tree::Tree::open(root) {
        prune_empty_in(&t, rel);
    }
}

pub(super) fn prune_empty_in(t: &crate::tree::Tree, rel: &str) {
    let mut comps: Vec<&str> = rel.split('/').collect();
    comps.pop();
    while !comps.is_empty() && t.rmdir(&comps.join("/")) {
        comps.pop();
    }
}

/// Resolve add pathspecs against one consistent view before modifying the index.
fn select_add(
    h: &Here<'_>,
    a: &crate::args::Parsed,
    specs: &[String],
    st: &Status,
    scan: &Path,
    index: &(impl fsutil::Src + ?Sized),
    quiet: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, Vec<String>)> {
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for c in &st.unstaged {
        if matches(specs, c.path()) {
            paths.insert(c.path().clone());
        }
    }
    if !a.has("-u") {
        for u in &st.untracked {
            if matches(specs, u) {
                paths.insert(u.clone());
            }
        }
    }
    // Ignored paths named explicitly.
    let mut ignored_named = Vec::new();
    for s in specs {
        if s.is_empty() {
            continue;
        }
        let in_scan = fsutil::lmeta(scan, s).is_some();
        let in_index = fsutil::lmeta(index, s).is_some();
        let matched = paths.iter().any(|p| p == s || p.starts_with(&format!("{s}/"))) || s.contains(['*', '?']);
        if !matched {
            if st.ignored.iter().any(|i| i == s || i.starts_with(&format!("{s}/"))) {
                if a.has("-f") {
                    for i in st.ignored.iter().filter(|i| *i == s || i.starts_with(&format!("{s}/"))) {
                        paths.insert(i.clone());
                    }
                } else {
                    ignored_named.push(h.rel(s));
                }
            } else if !in_scan && !in_index {
                return Err(exit(128, format!("fatal: pathspec '{}' did not match any files", h.rel(s))));
            }
        }
    }
    // A quiet overlay's files never go into the index: a named save takes them as they are.
    paths.retain(|p| !quiet.contains(p));
    #[cfg(target_os = "linux")]
    {
        include_linked_tracked(scan, index, &mut paths, quiet)?;
        paths.retain(|p| matches(specs, p));
    }
    Ok((paths, ignored_named))
}

/// The paths that `add` with these pathspecs can touch, with the ignore files that decide
/// their state: every parent folder's. `None` (the whole tree) when a spec names the root.
fn add_scan_limit(specs: &[String]) -> Option<BTreeSet<String>> {
    let mut out = BTreeSet::new();
    for s in specs {
        // A pattern is read from its last literal folder.
        let lit = match s.find(['*', '?', '[']) {
            Some(i) => s[..i].rfind('/').map(|j| &s[..j]).unwrap_or(""),
            None => s.as_str(),
        };
        if lit.is_empty() {
            return None;
        }
        out.insert(lit.to_string());
        let mut dir = String::new();
        let mut parts: Vec<&str> = lit.split('/').collect();
        parts.pop();
        for name in std::iter::once("").chain(parts.into_iter()) {
            if !name.is_empty() {
                if !dir.is_empty() {
                    dir.push('/');
                }
                dir.push_str(name);
            }
            for f in [".gitignore", ".layrignore"] {
                out.insert(if dir.is_empty() { f.to_string() } else { format!("{dir}/{f}") });
            }
        }
    }
    Some(out)
}

pub fn add(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .flag("-A|--all")
        .flag("-u|--update")
        .flag("-f|--force")
        .flag("-n|--dry-run")
        .flag("-v|--verbose")
        .flag("--no-all")
        .flag("-N|--intent-to-add")
        .flag("-p|--patch")
        .flag("-i|--interactive");
    let a = parse(&spec, args)?;
    if a.has("-p") || a.has("-i") {
        return Err(exit(
            1,
            "interactive add is not supported: write the hunks to a patch file and run 'layr apply --cached <file>'",
        ));
    }
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let mut specs = h.specs(&a.rest())?;
    if specs.is_empty() && !(a.has("-A") || a.has("-u")) {
        return Err(exit(0, "Nothing specified, nothing added.\nhint: Maybe you wanted to say 'layr add .'?"));
    }
    if specs.is_empty() {
        specs = vec![String::new()];
    }
    h.repo.authorize_line(ctx, &line, crate::repo::LineOp::Direct)?;
    // The stage and the working folder of the line: no other command of the line writes them meanwhile.
    let _line_lock = h.repo.line_lock(&line)?;
    // Another command of the line may have saved while this one waited for the lease.
    let line = h.repo.line(&line.id)?;
    // The status and the copy of the named paths read the working folder: seconds in a large
    // line. They run before the store lock; under it the copy is used when the head, the staging
    // content and the quiet overlay files did not change, else the read runs again under the
    // lock. Both reads compare only the paths the specs can touch.
    let limit = add_scan_limit(&specs);
    let read = |line: &Line, quiet: &BTreeSet<String>| -> Result<(crate::repo::Temp, BTreeSet<String>, Vec<String>)> {
        // A fast line reads its shadow: its mount has no APFS file identities.
        let work = h.repo.working_src(line)?;
        let (index, stage) = h.repo.index_source(line)?;
        let mut roots = vec![work.as_path()];
        if let Some(s) = &stage {
            roots.push(s.as_path());
        }
        let live = || {
            let st = h.repo.status_for_add(line, &work, &index, limit.as_ref())?;
            let (paths, ignored) = select_add(&h, &a, &specs, &st, &work, &index, quiet)?;
            crate::fs::observations::note_read(&work, &paths);
            let scan = crate::repo::Temp::selected(
                &Snap::native(&work),
                &paths.iter().cloned().collect::<Vec<_>>(),
                h.repo.p.scan_dir().join(crate::store::temp_name()),
            )?;
            Ok((scan, paths, ignored))
        };
        if let Some(read) = crate::fs::observations::validated_read(&roots, limit.as_ref(), live)? {
            return Ok(read);
        }
        // Without live read evidence (Linux), read a capture of the folder.
        let (st, scan, _it, index) = h.repo.status_light(line, limit.as_ref())?;
        let (paths, ignored) = select_add(&h, &a, &specs, &st, &scan.path, &index, quiet)?;
        Ok((scan, paths, ignored))
    };
    let (token, quiet) = (h.repo.index_token(&line)?, h.repo.quiet_paths(&line)?);
    // An early failure (a path that a concurrent change makes valid) is decided again under the lock.
    let early = (token, read(&line, &quiet), quiet);
    // The prepared scans (the one staged and a rejected early one) drop after the project lock.
    // Native cleanup may reclaim backing objects, which publication defers until the lock is released.
    let (scan, paths, ignored_named);
    let _lock = _line_lock.lock(&h.repo.p)?;
    let line = h.repo.line(&line.id)?;
    let quiet = h.repo.quiet_paths(&line)?;
    (scan, paths, ignored_named) = match early {
        (token, Ok(prepared), early_quiet) if early_quiet == quiet && token == h.repo.index_token(&line)? => prepared,
        _ => read(&line, &quiet)?,
    };
    if a.has("-n") {
        for p in &paths {
            let what = if fsutil::lmeta(&scan.path, p).is_some() { "add" } else { "remove" };
            outln!(ctx, "{what} '{}'", h.rel(p));
        }
        return Ok(0);
    }
    // Staging moves the entries out of the copy: name them first.
    let verbose: Vec<(&str, &String)> = if a.has("-v") {
        paths.iter().map(|p| (if fsutil::lmeta(&scan.path, p).is_some() { "add" } else { "remove" }, p)).collect()
    } else {
        Vec::new()
    };
    // The paths a named save compares (`Repo::record_staged`).
    let before = h.repo.staged_selection(&line)?;
    stage_paths(&h.repo, &line, &scan.path, &paths)?;
    h.repo.record_staged(&line, before, &paths)?;
    for (what, p) in verbose {
        outln!(ctx, "{what} '{}'", h.rel(p));
    }
    if !ignored_named.is_empty() {
        let mut m = String::from("The following paths are ignored by one of your .gitignore files:\n");
        for i in ignored_named {
            m.push_str(&format!("{i}\n"));
        }
        m.push_str("hint: Use -f if you really want to add them.");
        return Err(exit(1, m));
    }
    Ok(0)
}

pub fn rm(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().flag("--cached").flag("-r").flag("-f|--force").flag("-q|--quiet").flag("-n|--dry-run").value("--to");
    let a = parse(&spec, args)?;
    if a.get("--to").is_some() {
        return Err(exit(
            2,
            "layr rm --to was removed: a delete goes to the layer of the next named save. Use layr save -m <message> --to <ancestor>",
        ));
    }
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let specs = h.specs(&a.rest())?;
    if specs.is_empty() {
        return Err(exit(128, "usage: layr rm [--cached] [-r] [-f] <path>..."));
    }
    let (_lock, _w) = begin_change(ctx, &h.repo, &line)?;
    let line = h.repo.line(&line.id)?;
    let w = h.repo.working(&line);
    let stage = h.repo.ensure_stage(&line)?;
    let index = h.repo.stage_tree(&line, &stage)?;
    let layered = index.layered_storage();
    // Check every path first, then change the index, then the working folder.
    let mut plan: Vec<(String, Vec<String>)> = Vec::new();
    for s in &specs {
        match fsutil::lmeta(&index, s) {
            None => return Err(exit(128, format!("fatal: pathspec '{}' did not match any files", h.rel(s)))),
            Some(m) if m.is_dir() && !a.has("-r") => {
                return Err(exit(128, format!("fatal: not removing '{}' recursively without -r", h.rel(s))))
            }
            _ => {}
        }
        let mut files = Vec::new();
        if a.has("-n") {
            files.push(s.clone());
        } else if fsutil::lmeta(&index, s).map(|m| m.is_dir()).unwrap_or(false) {
            fsutil::walk(&index, s, &mut |rel, m| {
                if !m.is_dir() {
                    files.push(rel.to_string());
                }
                Ok(true)
            })?;
        } else {
            files.push(s.clone());
        }
        plan.push((s.clone(), files));
    }
    // Git's rule: a staged version that differs from both the head and the working file exists
    // nowhere else, so removing it needs -f.
    if !a.has("-f") {
        let head = h.repo.head_src(&line)?;
        let mut lost = Vec::new();
        for (_, files) in &plan {
            for f in files {
                if fsutil::lmeta(&index, f).is_some()
                    && !fsutil::same_entry(&index, f, &head, f, None)?
                    && !fsutil::same_entry(&index, f, &w, f, None)?
                {
                    lost.push(h.rel(f));
                }
            }
        }
        if !lost.is_empty() {
            let list: String = lost.iter().map(|f| format!("    {f}\n")).collect();
            let many = if lost.len() == 1 { "file has" } else { "files have" };
            return Err(exit(
                1,
                format!("error: the following {many} staged content different from both the\nfile and the HEAD:\n{list}(use -f to force removal)"),
            ));
        }
    }
    let mut removed = Vec::new();
    if a.has("-n") {
        removed.extend(plan.into_iter().flat_map(|(_, files)| files));
    } else {
        if let Some(layered) = layered {
            let none = crate::repo::Temp::directory(h.repo.p.scan_dir().join(crate::store::temp_name()), 0o700)?;
            let paths = plan.iter().map(|(path, _)| path.clone()).collect();
            layered.stage_entries(&none.path, &paths, h.repo.own(&line))?;
        } else {
            for (path, _) in &plan {
                fsutil::remove_entry(&stage, path)?;
            }
        }
        for (s, files) in plan {
            if !a.has("--cached") {
                for f in &files {
                    fsutil::remove_entry(&w, f)?;
                }
                if crate::tree::Tree::open(&w)?.stat(&s).map(|m| m.is_dir()).unwrap_or(false) {
                    crate::tree::Tree::open(&w)?.rmdir(&s);
                }
            }
            removed.extend(files);
        }
    }
    if !a.has("-q") {
        for r in removed {
            outln!(ctx, "rm '{}'", h.rel(&r));
        }
    }
    Ok(0)
}

pub fn mv(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().flag("-f|--force").flag("-n|--dry-run").flag("-k").flag("-v|--verbose");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let rest = h.specs(&a.rest())?;
    if rest.len() < 2 {
        return Err(exit(128, "usage: layr mv <source>... <destination>"));
    }
    let (_lock, _w) = begin_change(ctx, &h.repo, &line)?;
    let line = h.repo.line(&line.id)?;
    let w = h.repo.working(&line);
    let dst = rest.last().unwrap().clone();
    let dst_is_dir = fsutil::lmeta(&w, &dst).map(|m| m.is_dir()).unwrap_or(false);
    let mut moves = Vec::new();
    for src in &rest[..rest.len() - 1] {
        if fsutil::lmeta(&w, src).is_none() {
            return Err(exit(128, format!("fatal: bad source, source={}, destination={}", h.rel(src), h.rel(&dst))));
        }
        let name = src.rsplit('/').next().unwrap_or(src);
        let target = if dst_is_dir {
            if dst.is_empty() {
                name.to_string()
            } else {
                format!("{dst}/{name}")
            }
        } else {
            dst.clone()
        };
        if fsutil::lmeta(&w, &target).is_some() && !a.has("-f") {
            return Err(exit(128, format!("fatal: destination exists, source={}, destination={}", h.rel(src), h.rel(&target))));
        }
        moves.push((src.clone(), target));
    }
    if a.has("-n") {
        for (s, t) in &moves {
            outln!(ctx, "Renaming {} to {}", h.rel(s), h.rel(t));
        }
        return Ok(0);
    }
    let tree = crate::tree::Tree::open(&w)?;
    for (s, t) in &moves {
        tree.mkdirs_for(t, h.repo.own(&line))?;
        tree.rename(s, t)?;
    }
    // A sparse index needs only the moved entries; complete indexes retain native captures.
    let stage = h.repo.ensure_stage(&line)?;
    let sparse = h.repo.stage_tree(&line, &stage)?.layered_storage().is_some();
    let mut paths = BTreeSet::new();
    for (s, t) in &moves {
        paths.insert(s.clone());
        paths.insert(t.clone());
        if fsutil::lmeta(&w, t).map(|m| m.is_dir()).unwrap_or(false) {
            fsutil::walk(&w, t, &mut |rel, _| {
                paths.insert(rel.to_string());
                Ok(true)
            })?;
        }
    }
    let scan = if sparse {
        crate::repo::Temp::selected(
            &Snap::native(&w),
            &paths.iter().cloned().collect::<Vec<_>>(),
            h.repo.p.scan_dir().join(crate::store::temp_name()),
        )?
    } else {
        let scan = h.repo.scan(&line)?;
        for (s, _) in &moves {
            let stage = h.repo.ensure_full_stage(&line)?;
            if fsutil::lmeta(&stage, s).map(|m| m.is_dir()).unwrap_or(false) {
                fsutil::remove_entry(&stage, s)?;
            }
        }
        scan
    };
    stage_paths(&h.repo, &line, &scan.path, &paths)?;
    if a.has("-v") {
        for (s, t) in &moves {
            outln!(ctx, "Renaming {} to {}", h.rel(s), h.rel(t));
        }
    }
    Ok(0)
}

/// Read a file named by the caller with the caller's permissions.
/// Read at most `limit` bytes; more is an error (the service holds the input in memory).
pub fn read_limited(r: &mut dyn std::io::Read, limit: u64, what: &str) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(r, limit + 1), &mut v)?;
    if v.len() as u64 > limit {
        anyhow::bail!("{what} is larger than {} MiB", limit >> 20);
    }
    Ok(v)
}

/// A file named by the caller (a patch, a message, records), read with the caller's
/// permissions, or stdin for `-`.
pub fn read_caller_file(ctx: &Ctx, path: &str, limit: u64) -> Result<Vec<u8>> {
    if path == "-" {
        return read_limited(&mut std::io::stdin(), limit, "the input");
    }
    let p = if path.starts_with('/') { std::path::PathBuf::from(path) } else { ctx.cwd.join(path) };
    let mut f = crate::privs::as_caller_fs(ctx, || Ok(std::fs::File::open(&p)?))?;
    read_limited(&mut f, limit, path)
}

pub fn apply(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .flag("--cached")
        .flag("--index")
        .flag("--check")
        .flag("-R|--reverse")
        .flag("-v|--verbose")
        .flag("--stat")
        .flag("--numstat")
        .flag("--3way|-3")
        .value("-p")
        .flag("--recount")
        .flag("--unidiff-zero");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let files = a.rest();
    let patch: Vec<u8> = if files.is_empty() || files[0] == "-" {
        read_caller_file(ctx, "-", fsutil::MAX_TEXT)?
    } else {
        let mut v = Vec::new();
        for f in &files {
            v.extend(read_caller_file(ctx, f, fsutil::MAX_TEXT)?);
        }
        v
    };
    let mut flags: Vec<String> = Vec::new();
    for f in ["-R", "--recount", "--unidiff-zero", "-v"] {
        if a.has(f) {
            flags.push(f.into());
        }
    }
    if let Some(p) = a.get("-p") {
        flags.push(format!("-p{p}"));
    }
    if a.has("--stat") || a.has("--numstat") {
        let mode = if a.has("--stat") { "--stat" } else { "--numstat" };
        let out = run_git_apply(ctx, Path::new("/"), &patch, &[mode.to_string()], ctx.caller.uid)?;
        ctx.print(&out);
        return Ok(0);
    }
    let to_stage = a.has("--cached") || a.has("--index");
    let to_work = !a.has("--cached");
    let (_line_lock, _w) = begin_line(ctx, &h.repo, &line, crate::repo::LineOp::Direct)?;
    let line = h.repo.line(&line.id)?;
    let own = h.repo.own(&line);
    // The staging line is private to the service (applied as root, then given to the owner);
    // the working folder belongs to the owner, so the patch is applied there as the owner.
    let mut targets: Vec<(std::path::PathBuf, u32)> = Vec::new();
    if to_stage {
        targets.push((h.repo.ensure_full_stage(&line)?, rustix::process::geteuid().as_raw()));
    }
    if to_work {
        targets.push((h.repo.working(&line), line.owner));
    }
    // Check all targets first, then apply.
    for (t, uid) in &targets {
        let mut f = flags.clone();
        f.push("--check".into());
        run_git_apply(ctx, t, &patch, &f, *uid)?;
    }
    if a.has("--check") {
        return Ok(0);
    }
    let touched = patch_paths(&patch);
    for (t, uid) in &targets {
        run_git_apply(ctx, t, &patch, &flags, *uid)?;
        if *uid == 0 {
            if let Some((u, g)) = own {
                for p in &touched {
                    if let Ok(full) = fsutil::safe_join(t, p) {
                        if full.symlink_metadata().is_ok() {
                            fsutil::chown_nofollow(&full, u, g)?;
                        }
                    }
                }
            }
        }
    }
    Ok(0)
}

fn patch_paths(patch: &[u8]) -> Vec<String> {
    let mut v = Vec::new();
    for l in String::from_utf8_lossy(patch).lines() {
        for pre in ["+++ b/", "--- a/"] {
            if let Some(p) = l.strip_prefix(pre) {
                v.push(p.trim().to_string());
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

fn run_git_apply(ctx: &Ctx, dir: &Path, patch: &[u8], flags: &[String], uid: u32) -> Result<String> {
    use std::io::Write;
    let mut c = std::process::Command::new("git");
    c.arg("apply").args(flags).arg("-").current_dir(dir);
    // A service may apply the staging tree as root. Never take executable or
    // config paths from a different caller when doing that privileged work.
    let mut env = if uid == ctx.caller.uid && uid == rustix::process::geteuid().as_raw() {
        crate::privs::pick_env(ctx, &["PATH", "GIT_CONFIG_GLOBAL"])
    } else {
        Vec::new()
    };
    env.extend([
        ("GIT_CEILING_DIRECTORIES".to_string(), dir.parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned()),
        ("GIT_DIR".to_string(), "/nonexistent-layr".to_string()),
    ]);
    if uid == ctx.caller.uid {
        crate::privs::command_as_caller(&mut c, ctx, &env)?;
    } else {
        crate::privs::command_as(&mut c, uid, &env)?;
    }
    c.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut ch = c.spawn()?;
    ch.stdin.take().unwrap().write_all(patch)?;
    let out = ch.wait_with_output()?;
    if !out.status.success() {
        return Err(exit(1, String::from_utf8_lossy(&out.stderr).trim().replace("/nonexistent-layr", "").to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A named save (`save -m`, with or without `-a`). Once it made a state, it names the files that
/// the save left out. The warning runs after the store lock is released.
pub fn commit(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let code = commit_state(ctx, args);
    if let Err(error) = ctx.captures.discard() {
        eprintln!("warning: {error:#}");
    }
    let code = code?;
    if code == 0 && !LEFT_OUT_SHOWN.with(|c| c.replace(false)) {
        if let Err(e) = warn_left_out(ctx) {
            eprintln!("warning: cannot list the files this save left out: {e:#}");
        }
    }
    Ok(code)
}

/// The options of a named save that its checks use.
#[derive(Clone, Copy, Default)]
pub(crate) struct NamedOpts {
    allow_empty: bool,
    allow_markers: bool,
    amend: bool,
}

fn named_opts(a: &crate::args::Parsed) -> NamedOpts {
    NamedOpts { allow_empty: a.has("--allow-empty"), allow_markers: a.has("--allow-conflict-markers"), amend: a.has("--amend") }
}

/// The checks of a named save that read only the changes and the trees: nothing to save (None), the
/// conflict markers, the conflicts that stay open (into `state`), and the secret check. Returns the
/// staged changes and the conflicts that the save clears. On APFS they run before the project lock,
/// on the clone, which does not change.
pub(crate) fn named_checks(
    ctx: &Ctx,
    repo: &Repo,
    head: &crate::model::StateRec,
    state: &mut crate::model::StateRec,
    head_root: &crate::repo::Snap,
    new_root: &crate::repo::Snap,
    line: &Line,
    all_changes: &[EntryChange],
    opts: NamedOpts,
) -> Result<Option<(Vec<EntryChange>, Vec<crate::model::Conflict>)>> {
    let staged: Vec<EntryChange> = all_changes.iter().filter(|c| !skip_path(c.path())).cloned().collect();
    if staged.is_empty() && !opts.allow_empty && !opts.amend {
        return Ok(None);
    }
    // A file with a full set of conflict markers is no result of a merge: refuse it unless asked.
    if !opts.allow_markers {
        let _t = crate::trace::span("conflict markers");
        let mut marked = Vec::new();
        for c in &staged {
            if !c.new().is_some_and(|m| m.is_file() && m.size <= fsutil::MAX_TEXT) {
                continue;
            }
            if crate::repo::has_markers(&fsutil::read_file(new_root, c.path())?) {
                marked.push(c.path().clone());
            }
        }
        if !marked.is_empty() {
            return Err(exit(
                1,
                format!("error: conflict markers in {}: resolve them, or save with --allow-conflict-markers.", marked.join(", ")),
            ));
        }
    }
    // Content conflicts stay listed while the committed file has markers; the commit clears the other kinds.
    let mut cleared = Vec::new();
    for c in &head.conflicts {
        if (c.uses_markers()) && conflict_open(new_root, c)? {
            state.conflicts.push(c.clone());
        } else {
            cleared.push(c.clone());
        }
    }
    let secrets = crate::trace::span("secret check");
    crate::secrets::check_changes(ctx, repo, head_root, new_root, &line.head, all_changes)?;
    drop(secrets);
    Ok(Some((staged, cleared)))
}

/// The immutable index and its comparison are prepared before the project lock.
struct NamedPrepared<'p, 's> {
    head_id: String,
    head_root: crate::repo::Snap,
    publication: crate::source::publication::IndexPublication<'p, 's>,
    state: crate::model::StateRec,
    /// The staged changes and the conflicts that the save clears; None: nothing to save.
    checks: Option<(Vec<EntryChange>, Vec<crate::model::Conflict>)>,
}

/// Clone the index of `line` and compare the clone with the head. Call with the line lock held and
/// without the project lock. A failure changes no record.
fn prepare_named_save<'p, 's>(
    ctx: &Ctx,
    repo: &'p Repo<'s>,
    line: &Line,
    head: &crate::model::StateRec,
    message: &str,
    opts: NamedOpts,
) -> Result<NamedPrepared<'p, 's>> {
    let amend = opts.amend;
    let head_root = repo.state_src(&line.head)?;
    let parents = if amend { head.parents.clone() } else { vec![line.head.clone()] };
    // Outside the paths that `add` recorded for exactly this index, it is the head.
    let (publication, staged) =
        repo.freeze_with_selection(line, || crate::source::publication::IndexPublication::prepare(repo, line, &head_root))?;
    let mut state = repo.state_record(
        ctx,
        publication.id().to_owned(),
        StateKind::Commit,
        parents,
        message,
        Some(line),
        publication.subvol().to_owned(),
    );
    state.running = publication.consistency()?.running();
    if amend {
        state.change_id = head.change_id.clone();
    }
    let new_root = publication.source()?;
    // An attribute-only change that `add` staged is a change of the state.
    let compared = crate::objstore::compare(&head_root, new_root.clone(), staged.as_ref())?;
    let checks = named_checks(ctx, repo, head, &mut state, &head_root, &new_root, line, &compared.files, opts)?;
    if checks.is_some() {
        publication.synchronize()?;
    }
    compared.record(&repo.p, &mut state)?;
    Ok(NamedPrepared { head_id: line.head.clone(), head_root, publication, state, checks })
}

fn commit_state(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .value("-m|--message")
        .value("-F|--file")
        .flag("-a|--all")
        .flag("-A")
        .flag("--amend")
        .flag("--allow-empty")
        .flag("--no-verify|-n")
        .flag("-q|--quiet")
        .flag("-v|--verbose")
        .flag("--no-edit")
        .flag("--allow-conflict-markers")
        .value("--author")
        .flag("-s|--signoff")
        .value("--to")
        .flag("--json");
    let a = parse(&spec, args)?;
    // `--json` prints one object in place of the text (docs/commands.md, "save --json").
    let json = a.has("--json");
    let quiet = a.has("-q") || json;
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let mut message: String = a.all("-m").join("\n\n");
    if let Some(f) = a.get("-F") {
        message = String::from_utf8_lossy(&read_caller_file(ctx, f, fsutil::MAX_TEXT)?).into_owned();
    }
    let head = h.repo.state(&line.head)?;
    let stacked = h.repo.is_stacked(&line)?;
    if stacked && a.has("-A") {
        return Err(exit(2, "error: -A is not available in a line with overlays yet; run 'layr add -A' first"));
    }
    let to = a.get("--to");
    if !stacked {
        // Without overlays every change goes to the shared set. An overlay target here would publish
        // what was meant to stay private: refuse it, before any work.
        refuse_overlay_target(&h.repo, &line, to)?;
    }
    if a.has("--amend") {
        if stacked {
            return Err(exit(1, "error: --amend is not available in a line with overlays yet; make a new state"));
        }
        // The amended state replaces the head: the line's history changes.
        h.repo.authorize_line(ctx, &line, crate::repo::LineOp::Rewrite)?;
    }
    if a.has("--amend") && message.is_empty() {
        message = head.message.clone();
    }
    let message = message.trim_end().to_string();
    if message.is_empty() {
        return Err(exit(1, "Cannot save a state with an empty message (use -m <message>)."));
    }
    // A virtual line saves every change of its view (docs/views.md).
    #[cfg(target_os = "macos")]
    if let Some(v) = crate::views::of(&h.repo, &line) {
        // The save of a virtual line knows no layers: in the view of an overlay it would write `main`.
        if stacked {
            return Err(exit(1, "error: a virtual line cannot save the view of an overlay; run 'layr overlay use main' or use a folder line"));
        }
        if ["--amend", "--allow-empty", "--author", "-s", "--allow-conflict-markers"].iter().any(|f| a.has(f)) {
            return Err(exit(2, "a virtual line takes only 'layr save -m <message>' for now (docs/views.md)"));
        }
        return crate::cmd::view_ops::save(ctx, &h, &line, &v, &message, a.has("-q"), json);
    }
    #[cfg(target_os = "linux")]
    let virtual_save = {
        crate::views::ensure_no_pending_move(&h.repo, &line)?;
        crate::views::of(&h.repo, &line).is_some()
    };
    #[cfg(target_os = "linux")]
    if virtual_save && stacked {
        return Err(exit(1, "error: a virtual line cannot save the view of an overlay; run 'layr overlay use main' or use a folder line"));
    }
    #[cfg(not(target_os = "linux"))]
    let virtual_save = false;
    if virtual_save && ["--amend", "--allow-empty", "--author", "-s", "--allow-conflict-markers"].iter().any(|f| a.has(f)) {
        return Err(exit(2, "a virtual line takes only 'layr save -m <message>' for now (docs/views.md)"));
    }
    // In a line with overlays the owner commits; a change of the shared set also needs the line's
    // rule (commit_layers checks it), so a protected line takes commits of its overlays only.
    let op = if stacked { crate::repo::LineOp::Save } else { crate::repo::LineOp::Direct };
    h.repo.authorize_line(ctx, &line, op)?;
    // The head of the line and its working folder: the line lock holds from here to the end of the
    // save. A refused save fails before this wait.
    let _line_lock = h.repo.line_lock(&line)?;
    // -a stages the changed tracked files like `add -u`, and -A also the new files that are not ignored, like
    // `add -A`. Both read the working folder before the store lock (a status of a large line took tens of seconds
    // under it).
    if (a.has("-a") || a.has("-A") || virtual_save) && !stacked {
        add(ctx, &[if virtual_save || a.has("-A") { "-A" } else { "-u" }.to_string()])?;
    }
    if !stacked {
        h.repo.restore_caches(&line)?;
    }
    let nothing = |h: &Here, line: &Line| -> Result<i32> {
        if json {
            outln!(ctx, "{}", nothing_json(line));
            return Ok(1);
        }
        let (mut st2, _s2, _i2, _x2) = h.repo.status(line)?;
        st2.drop_paths(&h.repo.quiet_paths(line)?);
        outln!(ctx, "On line {}", line.name);
        if !st2.unstaged.is_empty() {
            outln!(ctx, "Changes not staged for a state:");
            for c in &st2.unstaged {
                outln!(ctx, "\tmodified:   {}", h.rel(c.path()));
            }
            outln!(ctx, "\nno changes added to a state (use \"layr add\" and/or \"layr save -a -m <message>\")");
        } else if !st2.untracked.is_empty() {
            outln!(ctx, "nothing added to a state but untracked files present (use \"layr add\" to track)");
        } else {
            outln!(ctx, "nothing to save, working tree clean");
        }
        Ok(1)
    };
    // A git command that moved .git/HEAD refuses the save before "nothing to save" (t65).
    crate::gitbridge::check_git_head(&h.repo, &line)?;
    // Freeze and compare the index before the project lock. The line lease keeps
    // the stage and the head unchanged until publication.
    let mut prepared =
        if stacked { None } else { Some(prepare_named_save(ctx, &h.repo, &line, &head, &message, named_opts(&a))?) };
    if prepared.as_ref().is_some_and(|np| np.checks.is_none()) {
        return nothing(&h, &line);
    }
    // Cache folders become layers, get their receipts, and their copies are made, before the lock (rule 90), and
    // only for a save that captures them.
    let prepared_caches = if stacked { Ok(Default::default()) } else { h.repo.prepare_named_cache_parts(&line)? };
    {
        let _ready = crate::trace::span("prepared named save ready");
    }
    crate::store::test_pause();
    let lock = _line_lock.lock(&h.repo.p)?;
    let line = h.repo.line(&line.id)?;
    if let Some(np) = &prepared {
        if line.head != np.head_id {
            return Err(exit(
                1,
                format!(
                    "line {} moved during the command (head {} -> {}); run it again",
                    line.name,
                    ids::short(&np.head_id),
                    ids::short(&line.head)
                ),
            ));
        }
    }
    crate::gitbridge::check_git_head(&h.repo, &line)?;
    crate::repo::recover_cache_replacements(&h.repo.working(&line))?;
    let author = a
        .get("--author")
        .and_then(|au| au.split_once('<').map(|(n, e)| (n.trim().to_string(), e.trim_end_matches('>').trim().to_string())));
    if stacked {
        let out = if json {
            Output::Json
        } else if quiet {
            Output::Quiet
        } else {
            Output::Text
        };
        return commit_stacked(&lock, ctx, &h, &line, &message, a.has("-a"), a.has("--allow-empty"), out, author, to, nothing);
    }
    let NamedPrepared { head_root, mut state, mut publication, checks, .. } =
        prepared.take().ok_or_else(|| anyhow::anyhow!("named save was not prepared"))?;
    let (staged, cleared) = checks.ok_or_else(|| anyhow::anyhow!("named save has no checks"))?;
    if let Some((n, e)) = author {
        state.author.name = n;
        state.author.email = e;
    }
    // The part of each build-output overlay (docs/overlays.md, section 1a, slice 6): a folder that
    // changed gets a new part saved with this state; the state names the parts.
    for (overlay, part) in h.repo.save_named_cache_parts(&lock, ctx, &line, &state.id, &prepared_caches) {
        state.parts.entry(overlay).or_insert(part);
    }
    // `named_checks` checked the conflicts and the secrets of this content.
    let mut data = serde_json::json!({"line": line.id});
    if a.has("--amend") {
        data["version"] = serde_json::to_value(crate::model::VersionOperation {
            state: state.id.clone(),
            kind: "amend".into(),
            source: head.id.clone(),
            target_line: Some(line.id.clone()),
            target_head: line.head.clone(),
        })?;
    }
    if !publication.publish()? {
        return Err(exit(1, format!("error: the staging content of line {} changed during the save; run it again", line.name)));
    }
    crate::store::failpoint("pending-renamed");
    crate::store::failpoint("before-record");
    publication.record_attempted();
    let rec = {
        let _t = crate::trace::span("move head");
        h.repo.move_head(&lock, ctx, "commit", &line, &state.id, vec![state.clone()], None, data)
    };
    if let Err(error) = &rec {
        publication.publication_failed(error);
    }
    rec?;
    // The history limit of each overlay counts the parts of the new head: a part of the old head
    // that no state keeps now goes.
    let named: std::collections::BTreeSet<&String> = state.parts.keys().chain(head.parts.keys()).collect();
    for name in named {
        h.repo.after_overlay_move(ctx, name);
    }
    crate::store::failpoint("after-record");
    {
        let _t = crate::trace::span("drop stage");
        h.repo.drop_stage(&line)?;
    }
    crate::store::failpoint("after-drop");
    // The output reads the trees: it runs after the project lock is released. The journal of the
    // pending save goes after it too: the record is the commit, and the recovery of another
    // command leaves the journal of a live process alone (and finishes it after a crash).
    drop(lock);
    publication.finish()?;
    let new_root = h.repo.state_src(&state.id)?;
    if json {
        let staged = changes::with_renames(&head_root, &new_root, staged);
        let mut out = saved_json(&line, &state, &diff::file_diffs(&head_root, &new_root, &staged)?);
        out["amend"] = serde_json::json!(a.has("--amend"));
        // The files that the save left out, also in the object: a tool that reads only stdout sees them.
        match left_out(ctx) {
            Ok((untracked, modified)) => {
                out["left_out"] = serde_json::json!({"untracked": untracked, "modified": modified});
                print_left_out(&untracked, &modified);
                LEFT_OUT_SHOWN.with(|c| c.set(true));
            }
            Err(e) => eprintln!("warning: cannot list the files this save left out: {e:#}"),
        }
        outln!(ctx, "{out}");
    } else if !quiet {
        let root = if parents_empty(&state) { " (root-state)" } else { "" };
        outln!(ctx, "[{}{} {}] {}", line.name, root, ids::short(&state.id), message.lines().next().unwrap_or(""));
        // `publish` moved the clone into the state folder: read the saved state.
        let staged = changes::with_renames(&head_root, &new_root, staged);
        print_summary(ctx, &head_root, &new_root, &staged)?;
        for c in &cleared {
            outln!(ctx, " resolved conflict: {} ({})", c.path, c.kind());
        }
        if !state.conflicts.is_empty() {
            outln!(ctx, "warning: {} file(s) still have conflict markers; see 'layr status'", state.conflicts.len());
        }
    }
    Ok(0)
}

thread_local! {
    /// The JSON output of a named save already named the files that it left out.
    static LEFT_OUT_SHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Prints on stderr the files that a named save left out: untracked files, and tracked files whose
/// working content differs from the new state. Prints nothing when none are left out.
fn warn_left_out(ctx: &Ctx) -> Result<()> {
    let (untracked, modified) = left_out(ctx)?;
    print_left_out(&untracked, &modified);
    Ok(())
}

fn print_left_out(untracked: &[String], modified: &[String]) {
    for msg in [left_out_line("untracked", untracked), left_out_line("modified, not added", modified)].into_iter().flatten() {
        eprintln!("{msg}");
    }
}

/// The files that a named save left out: untracked files, and tracked files whose working content differs from the
/// new state. Paths are relative to the current folder.
fn left_out(ctx: &Ctx) -> Result<(Vec<String>, Vec<String>)> {
    let h = here(ctx)?;
    let line = h.line()?.clone();
    #[cfg(target_os = "macos")]
    let line = h.repo.line(&line.id)?;
    // A virtual line saves every change: nothing is left out.
    #[cfg(target_os = "macos")]
    if crate::views::of(&h.repo, &line).is_some() {
        return Ok((Vec::new(), Vec::new()));
    }
    let filtered = h.repo.filtered_view(ctx, &line)?.is_some();
    let st = shown_status(ctx, &h, &line, filtered, true)?;
    let conflicted: BTreeSet<String> = st.conflicts.iter().map(|c| c.path.clone()).collect();
    let untracked: Vec<String> = untracked_list(&st, "normal").iter().map(|p| h.rel(p)).collect();
    let mut modified: Vec<String> =
        st.unstaged.iter().filter(|c| !conflicted.contains(c.path())).map(|c| h.rel(c.path())).collect();
    modified.sort();
    Ok((untracked, modified))
}

/// One warning line: the first 20 paths, then the number of the others.
fn left_out_line(kind: &str, paths: &[String]) -> Option<String> {
    const SHOWN: usize = 20;
    if paths.is_empty() {
        return None;
    }
    let mut text = paths.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > SHOWN {
        text.push_str(&format!(", and {} more", paths.len() - SHOWN));
    }
    Some(format!("not saved ({kind}): {text}"))
}

/// The summary of a commit: the short statistics and the created, deleted and moved files.
fn print_summary(ctx: &Ctx, old: &Snap, new: &Snap, list: &[EntryChange]) -> Result<()> {
    print_fds(ctx, &diff::file_diffs(old, new, list)?);
    Ok(())
}

fn print_fds(ctx: &Ctx, fds: &[diff::FileDiff]) {
    ctx.print(&diff::shortstat(fds));
    for f in fds {
        match (&f.old, &f.new) {
            (None, Some(n)) => outln!(ctx, " create mode {:06o} {}", n.mode, n.path),
            (Some(o), None) => outln!(ctx, " delete mode {:06o} {}", o.mode, o.path),
            (Some(o), Some(n)) if o.path != n.path => outln!(ctx, " rename {} => {} ({}%)", o.path, n.path, f.similarity()),
            _ => {}
        }
    }
}

/// A commit in a line with overlays: the change list split by layer, a new state for each
/// changed layer (docs/overlays.md, section 3.2).
#[allow(clippy::too_many_arguments)]
fn commit_stacked(
    locked: &crate::store::LockedProject<'_>,
    ctx: &Ctx,
    h: &Here,
    line: &Line,
    message: &str,
    all: bool,
    allow_empty: bool,
    out: Output,
    author: Option<(String, String)>,
    to: Option<&str>,
    nothing: impl Fn(&Here, &Line) -> Result<i32>,
) -> Result<i32> {
    let repo = &h.repo;
    let layers = repo.layers(line)?;
    repo.check_stack(line, &layers)?;
    let base = repo.head_tree(line)?;
    let src = match repo.current_stage(line)? {
        Some(s) => s,
        None => base.clone(),
    };
    // The committed tree: the index, with `-a` the changed files too (staged into a copy, so a
    // refused commit leaves the index as it was). It becomes the line's base.
    // The files of `overlay move` come from the working folder as they are now.
    let pending = repo.pending_moves(line);
    // A quiet overlay's files come from the working folder too (they never enter the index).
    let quiet_files = repo.quiet_paths(line)?;
    let new_tree = if all || !pending.is_empty() || !quiet_files.is_empty() {
        let (st, scan, _it, _index) = repo.status(line)?;
        let mut paths: BTreeSet<String> = BTreeSet::new();
        if all {
            paths.extend(st.unstaged.iter().map(|c| c.path().clone()));
        }
        paths.extend(st.unstaged.iter().filter(|c| quiet_files.contains(c.path())).map(|c| c.path().clone()));
        paths.extend(pending.keys().cloned());
        let work = repo.temp_work(&src)?;
        stage_into(repo, line, &work.path, &scan.path, &paths)?;
        repo.temp_snapshot(&work.path, true)?
    } else {
        repo.temp_snapshot(&src, true)?
    };
    let summary = out != Output::Quiet;
    let done =
        match crate::overlay::commit_layers(locked, ctx, repo, line, &layers, new_tree, message, allow_empty, author, summary, to)? {
            Some(d) => d,
            None => return nothing(h, line),
        };
    repo.drop_stage(line)?;
    repo.set_pending_moves(line, &BTreeMap::new())?;
    // The patches of the view that wait for a merge with the parent merge now (docs/overlays.md section 1):
    // the save made their paths clean, or it changed the parent (`--to`). A failure leaves them waiting and
    // never undoes the save.
    let merged = match crate::overlay::rebase_patches(ctx, repo, &repo.line(&line.id)?) {
        Ok(msgs) => msgs,
        Err(e) => {
            eprintln!("warning: the patches of the view wait for a merge with the parent: {e:#}");
            Vec::new()
        }
    };
    if out == Output::Json {
        let overlays: Vec<_> = done
            .overlays
            .iter()
            .map(|(n, s)| serde_json::json!({"overlay": n, "state": s.id, "short": ids::short(&s.id)}))
            .collect();
        // Only overlays changed: the line has no new state of its own.
        let mut value = match &done.shared {
            Some(s) => saved_json(line, s, &done.fds),
            None => {
                let (changed, insertions, deletions) = diff::totals(&done.fds);
                serde_json::json!({"saved": true, "state": null, "short": null, "line": line_json(line), "message": message,
                    "parents": [], "conflicts": 0,
                    "files": {"changed": changed, "insertions": insertions, "deletions": deletions}})
            }
        };
        value["amend"] = serde_json::json!(false);
        value["overlays"] = serde_json::json!(overlays);
        value["parent_merge"] = serde_json::json!(merged);
        outln!(ctx, "{value}");
    } else if out == Output::Text {
        let subject = message.lines().next().unwrap_or("");
        match &done.shared {
            Some(s) => outln!(ctx, "[{} {}] {subject}", line.name, ids::short(&s.id)),
            None => {
                let (n, s) = &done.overlays[0];
                outln!(ctx, "[{} overlay {n} {}] {subject}", line.name, ids::short(&s.id));
            }
        }
        for (i, (n, s)) in done.overlays.iter().enumerate() {
            if done.shared.is_some() || i > 0 {
                outln!(ctx, " overlay {n}: {}", ids::short(&s.id));
            }
        }
        print_fds(ctx, &done.fds);
        for m in &merged {
            outln!(ctx, "{m}");
        }
        // Which paths of the saved overlays are patches, hidden, or wait for a merge with the parent.
        let line = repo.line(&line.id)?;
        for r in repo.patch_report(&line)? {
            if done.overlays.iter().any(|(n, _)| *n == r.overlay) {
                for l in r.lines() {
                    outln!(ctx, " {l}");
                }
            }
        }
    }
    Ok(0)
}

/// `save --to <overlay>` in a line that shows no overlays: the change would go to `main`. Only `main`
/// is on the path of that view. The text is the one of `save_target` for a name that is not on the
/// path, so it does not tell whether a hidden overlay of that name exists.
fn refuse_overlay_target(_repo: &crate::repo::Repo, line: &Line, to: Option<&str>) -> Result<()> {
    match to {
        None | Some(crate::overlay::MAIN) => Ok(()),
        Some(name) => Err(exit(
            1,
            format!(
                "error: --to {name}: overlay '{name}' is not on the path of the view of line '{}' (main); name main or an overlay of that path",
                line.name
            ),
        )),
    }
}

/// What a named save prints.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Output {
    Text,
    Quiet,
    Json,
}

/// A line in the JSON of a save.
pub(crate) fn line_json(line: &Line) -> serde_json::Value {
    serde_json::json!({"id": line.id, "name": line.name})
}

/// The JSON of a named save (`layr save -m --json`, docs/commands.md): the new state, its line, message
/// and parents, the numbers of the text summary (`fds`: the changes from the old head), and the number of
/// files that still have conflict markers.
pub(crate) fn saved_json(line: &Line, state: &crate::model::StateRec, fds: &[diff::FileDiff]) -> serde_json::Value {
    let (changed, insertions, deletions) = diff::totals(fds);
    serde_json::json!({
        "saved": true,
        "state": state.id,
        "short": ids::short(&state.id),
        "line": line_json(line),
        "message": state.message,
        "parents": state.parents,
        "conflicts": state.conflicts.len(),
        "files": {"changed": changed, "insertions": insertions, "deletions": deletions},
    })
}

/// The JSON of a named save that found nothing to save (exit status 1, as the text).
pub(crate) fn nothing_json(line: &Line) -> serde_json::Value {
    serde_json::json!({"saved": false, "state": null, "short": null, "line": line_json(line), "reason": "nothing to save"})
}

fn parents_empty(s: &crate::model::StateRec) -> bool {
    s.parents.is_empty()
}

/// Make `target` match `source` for paths matching `specs`, without touching other paths.
/// `keep_untracked`: paths absent from `known` (the previous index) are left alone.
#[allow(clippy::too_many_arguments)]
fn restore_paths(
    repo: &Repo,
    line: &Line,
    source: &Snap,
    target_view: &Path,
    target: &Path,
    specs: &[String],
    known: Option<&Snap>,
) -> Result<Vec<String>> {
    // The index keeps the times of the state; the working folder gets the current time.
    let to_work = known.is_some();
    let own = repo.own(line);
    let mut done = Vec::new();
    for c in changes::without_moves(changes::file_changes(target_view, source)?) {
        if skip_path(c.path()) || !matches(specs, c.path()) {
            continue;
        }
        if c.new().is_none() {
            if let Some(k) = known {
                if fsutil::lmeta(k, c.path()).is_none() {
                    continue;
                }
            }
            fsutil::remove_entry(target, c.path())?;
        } else {
            if to_work {
                fsutil::copy_work_entry(source, c.path(), target, c.path(), own)?;
            } else {
                fsutil::copy_entry(source, c.path(), target, c.path(), own)?;
            }
        }
        done.push(c.path().clone());
    }
    Ok(done)
}

pub fn restore(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .flag("-S|--staged")
        .flag("-W|--worktree")
        .value("-s|--source")
        .flag("--ours")
        .flag("--theirs")
        .flag("-q|--quiet")
        .flag("--overlay")
        .flag("--no-overlay")
        .flag("--clean")
        .flag("--parent");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let specs = h.specs(&a.rest())?;
    if specs.is_empty() {
        return Err(exit(128, "fatal: you must specify path(s) to restore"));
    }
    // `--parent`: the version of the view of the parent of the overlay that the folder shows (docs/overlays.md
    // section 1), in the working folder and the stage; the next save then drops the overlay's entry, as it
    // equals the parent.
    if a.has("--parent") {
        if a.get("-s").is_some() || a.has("--ours") || a.has("--theirs") || a.has("-S") || a.has("--clean") {
            return Err(exit(128, "fatal: --parent restores the working folder from the parent view: use it without --source, --ours, --theirs, --staged and --clean"));
        }
        // The stage takes the version too, so the next save (with or without -a) drops the overlay's entry.
        return restore_impl(ctx, &h, &line, &specs, true, true, None, false, false, false, true);
    }
    let worktree = a.has("-W") || !a.has("-S");
    if a.has("--clean") && !worktree {
        return Err(exit(128, "fatal: --clean restores the working folder: use it without --staged only, or with --worktree"));
    }
    restore_impl(ctx, &h, &line, &specs, a.has("-S"), worktree, a.get("-s"), a.has("--ours"), a.has("--theirs"), a.has("--clean"), false)
}

#[allow(clippy::too_many_arguments)]
pub fn restore_impl(
    ctx: &Ctx,
    h: &Here,
    line: &Line,
    specs: &[String],
    staged: bool,
    worktree: bool,
    source: Option<&str>,
    ours: bool,
    theirs: bool,
    clean: bool,
    parent: bool,
) -> Result<i32> {
    // Restore changes the working folder and the stage, never the head: a protected line allows it.
    let (_line_lock, w) = begin_line(ctx, &h.repo, line, crate::repo::LineOp::Working)?;
    let line = h.repo.line(&line.id)?;
    let repo = &h.repo;
    if ours || theirs {
        let head = repo.state(&line.head)?;
        let wdir = repo.working(&line);
        let mut n = 0;
        for c in &head.conflicts {
            if !matches(&specs, &c.path) {
                continue;
            }
            let [_, our_state, their_state] = c.sides();
            let sid = if ours { our_state } else { their_state };
            let sid = match sid {
                Some(s) => s,
                None => continue,
            };
            let root = repo.state_src(&sid)?;
            if fsutil::lmeta(&root, &c.path).is_some() {
                fsutil::copy_work_entry(&root, &c.path, &wdir, &c.path, repo.own(&line))?;
            } else {
                fsutil::remove_entry(&wdir, &c.path)?;
            }
            n += 1;
        }
        if n == 0 {
            return Err(exit(1, "error: no conflict matches the given paths"));
        }
        if let Err(e) = record_working_checked(&_line_lock, ctx, repo, &line, "restore", w.clone()) {
            if matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
                put_back(repo, &line, w.as_deref());
            }
            return Err(e.into());
        }
        return Ok(0);
    }
    let (index, _it) = repo.index_view(&line)?;
    let head_root = repo.head_src(&line)?;
    let src_id = match source {
        Some(r) => Some(revs::resolve_state(repo, Some(&line), r)?),
        None => None,
    };
    // In a line with overlays a source state comes with the line's overlays in place.
    let layers = repo.layers(&line)?;
    let src_view = match &src_id {
        Some(id) if !layers.is_empty() => Some(repo.assemble(&line, id, &layers)?),
        _ => None,
    };
    // The view of the parent: the path of the view without its top overlay.
    let parent_view = if parent {
        let mut top = None;
        for (i, l) in layers.iter().enumerate() {
            if repo.patches_overlay(&l.overlay)? {
                top = Some(i);
            }
        }
        let top = top.ok_or_else(|| exit(1, format!("error: line '{}' shows main, which has no parent", line.name)))?;
        let below: Vec<_> = layers[..top].iter().filter(|l| repo.patches_overlay(&l.overlay).unwrap_or(false)).cloned().collect();
        Some(repo.assemble(&line, &line.head, &below)?)
    } else {
        None
    };
    let src_root = match &src_id {
        _ if parent_view.is_some() => snap(&parent_view.as_ref().unwrap().path),
        Some(_) if src_view.is_some() => snap(&src_view.as_ref().unwrap().path),
        Some(id) => repo.state_src(id)?,
        None => {
            if staged {
                head_root.clone()
            } else {
                index.clone()
            }
        }
    };
    let mut matched = false;
    if staged {
        let stage = repo.ensure_full_stage(&line)?;
        let view = repo.temp_snapshot(&stage, true)?;
        let d = restore_paths(repo, &line, &src_root, &view.path, &stage, specs, None)?;
        matched |= !d.is_empty();
    }
    if worktree {
        let scan = if crate::fs::prefers_captured_comparison(&repo.working(&line)) {
            repo.scan(&line)?
        } else {
            repo.scan_matching(&line, specs)?
        };
        let wdir = repo.working(&line);
        let d = restore_paths(repo, &line, &src_root, &scan.path, &wdir, specs, Some(&index))?;
        matched |= !d.is_empty();
        if clean {
            // `clean -fd` in the same operation: each new file the source does not have goes (ignored
            // ones stay), file by file, since a new folder may hold files of the source; then the
            // folders that this left empty and the source lacks.
            let (st, _scan, _it, _index) = repo.status(&line)?;
            let mut folders = BTreeSet::new();
            for f in st.untracked.iter().filter(|f| matches(specs, f) && fsutil::lmeta(&src_root, f).is_none()) {
                fsutil::remove_entry(&wdir, f)?;
                matched = true;
                let mut at = f.as_str();
                while let Some((parent, _)) = at.rsplit_once('/') {
                    folders.insert(parent.to_string());
                    at = parent;
                }
            }
            // Deepest first; a folder that still holds anything stays.
            for d in folders.iter().rev() {
                if fsutil::lmeta(&src_root, d).is_none() {
                    let _ = std::fs::remove_dir(wdir.join(d));
                }
            }
        }
    }
    if !matched {
        let exists =
            specs.iter().any(|s| fsutil::lmeta(&src_root, s).is_some() || fsutil::lmeta(&repo.working(&line), s).is_some());
        if !exists {
            return Err(exit(1, format!("error: pathspec '{}' did not match any file(s) known to layr", h.rel(&specs[0]))));
        }
    }
    if worktree {
        if let Err(e) = record_working_checked(&_line_lock, ctx, repo, &line, "restore", w.clone()) {
            if matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
                put_back(repo, &line, w.as_deref());
            }
            return Err(e.into());
        }
    }
    Ok(0)
}

/// Record a change of the working content only (for undo). The caller holds the project lock.
pub fn record_working(
    locked: &crate::store::LockedProject<'_>,
    ctx: &Ctx,
    repo: &Repo,
    line: &Line,
    op: &str,
    working_before: Option<String>,
) -> Result<()> {
    let (rec, _) = working_record(ctx, repo, line, op, working_before)?;
    repo.commit_record(locked, ctx, rec)?;
    Ok(())
}

/// `record_working` for a command that holds the line lock only (restore): the snapshot of the
/// folder is made first, and the record takes the project lock alone.
pub fn record_working_checked(
    leases: &crate::store::LineLeaseSet,
    ctx: &Ctx,
    repo: &Repo,
    line: &Line,
    op: &str,
    working_before: Option<String>,
) -> crate::db::PublishResult<()> {
    let (rec, states) = working_record(ctx, repo, line, op, working_before)?;
    let head = line.head.clone();
    repo.commit_line(leases, line, &head, |locked, _| repo.commit_record(locked, ctx, rec).map(|_| ())).inspect_err(|error| {
        if matches!(error, crate::db::CommitResolution::NotCommitted(_)) {
            crate::repo::discard_unrecorded(repo, &states);
        }
    })
}

/// The record of a working content change, with the snapshot of the folder after it.
fn working_record(
    ctx: &Ctx,
    repo: &Repo,
    line: &Line,
    op: &str,
    working_before: Option<String>,
) -> Result<(crate::model::DraftRecord, Vec<crate::model::StateRec>)> {
    let mut rec = crate::model::DraftRecord::new(op);
    let working_after = repo.after_state(ctx, line, op, &mut rec)?;
    rec.lines.insert(
        line.id.clone(),
        crate::model::LineChange {
            transition: crate::model::LineTransition::Move {
                before: repo.line_state(line, &line.head),
                after: repo.line_state(line, &line.head),
            },
            working_before: working_before,
            working_after: working_after,
        },
    );
    let states = rec.states.clone();
    Ok((rec, states))
}

/// `reset --hard <state>` when the tree of the state is the tree of the head and the working
/// folder matches the head (APFS): only the head moves, no file is touched. Returns false, with
/// nothing changed, in every other case.
fn reset_same_tree(ctx: &Ctx, repo: &Repo, line: &Line, target: &str) -> Result<bool> {
    let _t = crate::trace::span("reset same tree");
    let _line_lock = repo.line_lock(line)?;
    let line = repo.line(&line.id)?;
    repo.authorize_line(ctx, &line, reset_op(&line, target))?;
    if repo.current_stage(&line)?.is_some() {
        return Ok(false);
    }
    let w = repo.working(&line);
    let head = repo.head_src(&line)?;
    let tree = repo.state_src(target)?;
    // Equal trees: no entry differs (the root folder is not state content).
    if changes::candidates(&head, &tree)?.iter().any(|x| !x.path().is_empty() && !skip_path(x.path())) {
        return Ok(false);
    }
    // The working folder matches the head: a local change needs the full reset. The walk for
    // overlay folders (`cache_paths`) runs only when the working folder has a change.
    let Some(local) = crate::fs::observations::validated_read(&[&w], None, || changes::file_changes(&head, &w))? else {
        return Ok(false);
    };
    if !local.is_empty() {
        let regen = repo.cache_paths(&w)?;
        let keep = |p: &str| !skip_path(p) && !regen.iter().any(|r| p == r || p.starts_with(&format!("{r}/")));
        if local.iter().any(|x| keep(x.path()) || x.old_path().map(String::as_str).is_some_and(keep)) {
            return Ok(false);
        }
    }
    let _c = crate::trace::span("reset: check move");
    repo.check_move(ctx, &line, target)?;
    drop(_c);
    let head = line.head.clone();
    let rec = repo.head_record(ctx, "reset", &line, target, vec![], None, serde_json::json!({"mode": "hard"}))?;
    repo.commit_line(&_line_lock, &line, &head, |locked, _| repo.commit_record(locked, ctx, rec).map(|_| ()))?;
    repo.after_head_moved(&line, target);
    Ok(true)
}

/// The kind of change a reset to `target` is. A reset to the head moves no head: it changes only
/// the working folder and the stage, which a protected line allows. Any other target moves the
/// head, which a protected line refuses.
fn reset_op(line: &Line, target: &str) -> crate::repo::LineOp<'static> {
    if target == line.head {
        crate::repo::LineOp::Working
    } else {
        crate::repo::LineOp::Direct
    }
}

pub fn reset(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec =
        Spec::new().paths().flag("--soft").flag("--mixed").flag("--hard").flag("--keep").flag("--merge").flag("-q|--quiet");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let line = h.line()?.clone();
    // `reset [<rev>] -- <paths>` unstages.
    let mut pos = a.pos.clone();
    let mut paths = a.paths.clone();
    if !a.dashdash && pos.len() > 1 {
        paths = pos.split_off(1);
    } else if !a.dashdash && pos.len() == 1 && revs::resolve_state(&h.repo, Some(&line), &pos[0]).is_err() {
        paths = pos.clone();
        pos.clear();
    }
    if !paths.is_empty() {
        let specs = h.specs(&paths)?;
        let src = pos.first().map(|s| s.as_str()).unwrap_or("head");
        return restore_impl(ctx, &h, &line, &specs, true, false, Some(src), false, false, false, false);
    }
    let target = revs::resolve_state(&h.repo, Some(&line), pos.first().map(|s| s.as_str()).unwrap_or("head"))?;
    // APFS: an equal tree with a clean working folder moves only the head (`reset_same_tree`).
    if a.has("--hard") && !a.has("--soft") && h.repo.layers(&line)?.is_empty() && reset_same_tree(ctx, &h.repo, &line, &target)? {
        if !a.has("-q") {
            let s = h.repo.state(&target)?;
            outln!(ctx, "head is now at {} {}", ids::short(&target), s.message.lines().next().unwrap_or(""));
        }
        return Ok(0);
    }
    // The line lock holds for the whole reset: the working folder is written under it, and the
    // project lock only for the record of the head (`commit_line`).
    let _line_lock = h.repo.line_lock(&line)?;
    // APFS: the copy of the working folder and the tree of the target go before the project lock
    // (minutes under it in a large project). The working folder is never under the project lock.
    let prepared = if a.has("--hard") && h.repo.layers(&line)?.is_empty() {
        hard_reset_changes(&h.repo, &line, &h.repo.state_root(&target)?).ok()
    } else {
        None
    };
    let line = h.repo.line(&line.id)?;
    h.repo.authorize_line(ctx, &line, reset_op(&line, &target))?;
    let (_commit, w) = h.repo.save_working(ctx, &line, &_line_lock, "before a layr command")?;
    drop(_commit);
    let line = h.repo.line(&line.id)?;
    let repo = &h.repo;
    // The head may have moved before the lock: check again with the head read under it.
    repo.authorize_line(ctx, &line, reset_op(&line, &target))?;
    repo.check_move(ctx, &line, &target)?;
    // A line with overlays moves to the target with its overlays in place. A hard reset to a state
    // with parts shows its parts (docs/overlays.md, section 1a); the other modes keep the stack.
    let current = repo.layers(&line)?;
    let layers = if a.has("--hard") && !a.has("--soft") { repo.layers_at(&line, &target)? } else { current.clone() };
    let target_view = if layers.is_empty() { None } else { Some(repo.assemble(&line, &target, &layers)?) };
    let mode = if a.has("--soft") {
        "soft"
    } else if a.has("--hard") {
        "hard"
    } else if a.has("--keep") || a.has("--merge") {
        "keep"
    } else {
        "mixed"
    };
    // The tree of the target, for the modes that write files from it. A soft or mixed reset
    // moves the head only: a state in the object store gets no folder for it.
    // A state with objects and no folder (only line heads keep one): a copy of the folder of the
    // head with the paths that differ, not a write of every file. It also shares its data with
    // the working folder, so the comparison below needs no read of unchanged files.
    #[cfg(not(target_os = "macos"))]
    if target_view.is_none() && matches!(mode, "hard" | "keep") && !repo.p.has_state(&target) {
        if let Err(e) = crate::objstore::build_state_near(repo, &target, &line.head) {
            eprintln!("warning: state {} is built in full: {e:#}", crate::ids::short(&target));
        }
    }
    let target_root = match (&target_view, mode) {
        (Some(v), _) => v.path.clone(),
        (None, "hard" | "keep") => repo.state_root(&target)?,
        (None, _) => std::path::PathBuf::new(),
    };
    // A fast line: its scan has the objects of the working folder; with the objects of the target
    // the comparison reads no file whose object ids are equal (a target folder written apart
    // from the line shares no data with it).
    #[cfg(target_os = "linux")]
    if mode == "hard" && target_view.is_none() && crate::views::fast_of(repo, &line).is_some()
        && crate::object_tree::registered(&target_root).is_none()
    {
        if let Ok(Some((_, r))) = crate::objstore::verified(&repo.p, &target) {
            let reads = repo.p.meta_dir().join("object-reads");
            if let Ok(tree) = crate::object_tree::ObjectTree::new(crate::objstore::open(&repo.p)?, r, &reads) {
                crate::object_tree::register(&target_root, tree);
            }
        }
    }
    let (index, _it) = repo.index_view(&line)?;
    // A soft or mixed reset keeps the files: the state after the move reads the regenerable folders
    // that the save before it found (no second walk).
    if matches!(mode, "soft" | "mixed") {
        crate::repo::reuse_regenerable_memo(&repo.working(&line));
    }
    // The working folder is written under the line lock. The stage changes follow the commit.
    let wrote = match mode {
        "hard" => {
            {
                let (_scan, list) = match prepared {
                    Some(p) => p,
                    None => hard_reset_changes(repo, &line, &target_root)?,
                };
                let wdir = repo.working(&line);
                let own = repo.own(&line);
                let gone: Vec<&str> = list
                    .iter()
                    .filter(|c| c.new().is_none() && fsutil::lmeta(&index, c.path()).is_some())
                    .map(|c| c.path().as_str())
                    .collect();
                let write: Vec<&str> = list.iter().filter(|c| c.new().is_some()).map(|c| c.path().as_str()).collect();
                fsutil::replace_work_entries(&target_root, &wdir, &gone, &write, own)?;
            }
            true
        }
        "keep" => {
            let (st, _scan, _it2, _idx2) = repo.status(&line)?;
            let wdir = repo.working(&line);
            repo.apply_delta(&repo.head_tree(&line)?, &target_root, &wdir, repo.own(&line), &st.local_paths(), false)?;
            true
        }
        _ => false,
    };
    let head = line.head.clone();
    let mut data = serde_json::json!({"mode": mode});
    if layers != current {
        data["line"] = serde_json::json!(line.id);
        let changed: Vec<&str> =
            layers.iter().zip(&current).filter(|(n, o)| n.state != o.state).map(|(n, _)| n.overlay.as_str()).collect();
        data["overlays"] = serde_json::json!(changed);
    }
    let rec = repo.head_record(ctx, "reset", &line, &target, vec![], w.clone(), data);
    let committed = rec.map_err(crate::db::PublishError::from).and_then(|rec| {
        let states = rec.states.clone();
        repo.commit_line(&_line_lock, &line, &head, |locked, _| repo.commit_record(locked, ctx, rec).map(|_| ())).inspect_err(
            |error| {
                if matches!(error, crate::db::CommitResolution::NotCommitted(_)) {
                    crate::repo::discard_unrecorded(repo, &states);
                }
            },
        )
    });
    if let Err(e) = committed {
        if wrote && matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
            put_back(repo, &line, w.as_deref());
        }
        return Err(e.into());
    }
    // The line on each overlay follows: it shows the parts of the target from now on.
    if layers != current {
        repo.point_overlay_lines(ctx, &line, &layers, "reset")?;
    }
    repo.after_head_moved(&line, &target);
    // The stage follows the head. Its states are kept until the head moved.
    match mode {
        "soft" => {
            // Keep the index content, now based on the new head.
            let mut temps: Vec<Temp> = Vec::new();
            let index = repo.complete(index, &mut temps)?;
            let keep = repo.temp_snapshot(&index, true)?;
            repo.drop_stage(&line)?;
            let mut l2 = line.clone();
            l2.head = target.clone();
            let stage = repo.p.stage_path(&line.id);
            crate::fs::snapshot(&keep.path, &stage, false)?;
            repo.mark_stage(&l2)?;
        }
        _ => repo.drop_stage(&line)?,
    }
    if let Some(v) = target_view {
        repo.install_base(&line, v, &target, &layers)?;
    }
    if mode == "hard" && !a.has("-q") {
        let s = repo.state(&target)?;
        outln!(ctx, "head is now at {} {}", ids::short(&target), s.message.lines().next().unwrap_or(""));
    }
    // A mixed reset keeps the files: name the ones that now differ from the new head, as git
    // does, and the command that changes them.
    if mode == "mixed" && !a.has("-q") && target != line.head {
        let (st, _scan, _it, _idx) = repo.status(&repo.line(&line.id)?)?;
        if !st.unstaged.is_empty() {
            outln!(ctx, "Unstaged changes after reset:");
            for c in st.unstaged.iter().take(20) {
                outln!(ctx, "{}\t{}", if c.new().is_none() { 'D' } else { 'M' }, c.path());
            }
            if st.unstaged.len() > 20 {
                outln!(ctx, "... and {} more", st.unstaged.len() - 20);
            }
            let rev = pos.first().map(String::as_str).unwrap_or("head");
            eprintln!("hint: reset without --hard keeps the files; 'layr reset --hard {rev}' changes them");
        }
    }
    Ok(0)
}

/// Put the working folder back to the automatic state `w` that a refused command saved first. A
/// failure only warns: the command has failed already, and the folder check is in the message.
pub(crate) fn put_back(repo: &Repo, line: &Line, w: Option<&str>) {
    let Some(w) = w else { return };
    if let Err(e) = super::admin::restore_working(repo, line, w) {
        eprintln!("error: the working folder of {} could not be put back: {e:#}; check it with 'layr status'", line.name);
    }
}

/// The changes from the working folder to `target_root` that `reset --hard` applies: every
/// tracked path; untracked and ignored files stay. The scan stays alive with the list.
fn hard_reset_changes(repo: &Repo, line: &Line, target_root: &std::path::Path) -> Result<(Temp, Vec<EntryChange>)> {
    let scan = repo.scan(line)?;
    let list = changes::without_moves(changes::file_changes(&scan.path, target_root)?)
        .into_iter()
        .filter(|c| !skip_path(c.path()))
        .collect();
    Ok((scan, list))
}

pub fn clean(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new()
        .flag("-n|--dry-run")
        .flag("-f|--force")
        .flag("-d")
        .flag("-x")
        .flag("-X")
        .flag("-q|--quiet")
        .flag("-i|--interactive");
    let a = parse(&spec, args)?;
    if !a.has("-n") && !a.has("-f") {
        return Err(exit(128, "fatal: clean requires -f (force) or -n (dry run)"));
    }
    let h = here(ctx)?;
    let line = h.line()?.clone();
    let specs = h.specs(&a.rest())?;
    let targets = |st: &Status, scan: &Path, index: &Snap| -> Vec<String> {
        let t = clean_targets(st, scan, index, a.has("-d"), a.has("-x"), a.has("-X"));
        let mut t: Vec<String> = t.into_iter().filter(|t| matches(&specs, t.trim_end_matches('/'))).collect();
        t.sort();
        t
    };
    // A dry run only reads the folder: it takes no store lock.
    if a.has("-n") {
        let (st, scan, _it, index) = h.repo.status(&line)?;
        for t in targets(&st, &scan.path, &index) {
            outln!(ctx, "Would remove {}", h.rel(&t));
        }
        return Ok(0);
    }
    // Like restore, clean holds the line lease while changing the folder and captures
    // its after state before the short record publication lock.
    let (line_lock, w) = begin_line(ctx, &h.repo, &line, crate::repo::LineOp::Working)?;
    let line = h.repo.line(&line.id)?;
    let (st, scan, _it, index) = h.repo.status(&line)?;
    let targets = targets(&st, &scan.path, &index);
    let wdir = h.repo.working(&line);
    let mut trashed = false;
    for t in &targets {
        let rel = t.trim_end_matches('/');
        match fsutil::safe_join(&wdir, rel) {
            Ok(full) if full.symlink_metadata().is_ok_and(|m| m.is_dir()) && h.repo.p.trash_background(&full).is_ok() => {
                trashed = true
            }
            _ => fsutil::remove_entry(&wdir, rel)?,
        }
        if !a.has("-q") {
            outln!(ctx, "Removing {}", h.rel(t));
        }
    }
    // Kick once after the loop because the rate-limited emptier may have exited before the last move.
    if trashed {
        if let Ok(dir) = h.repo.p.trash_dir() {
            crate::store::spawn_trash_emptier(&dir);
        }
    }
    if !targets.is_empty() {
        if let Err(error) = record_working_checked(&line_lock, ctx, &h.repo, &line, "clean", w.clone()) {
            if matches!(error, crate::db::CommitResolution::NotCommitted(_)) {
                put_back(&h.repo, &line, w.as_deref());
            }
            return Err(error.into());
        }
    }
    Ok(0)
}

/// What `clean` removes, as git does. A folder goes whole only when nothing in it is in the
/// index and everything in it is of the kinds being removed: with `-X` an ignored folder, with
/// `-x` any new folder, without them a new folder that holds no ignored files. Otherwise the
/// files go one by one. Without `-d`, files in new folders stay.
fn clean_targets(st: &Status, scan: &Path, index: &Snap, dirs: bool, with_ignored: bool, only_ignored: bool) -> BTreeSet<String> {
    let rules = crate::ignore_rules::Rules::new(scan);
    let in_index = |d: &str| fsutil::lmeta(index, d).is_some();
    let folders = |p: &str| -> Vec<String> {
        let comps: Vec<&str> = p.split('/').collect();
        (1..comps.len()).map(|n| comps[..n].join("/")).collect()
    };
    // The topmost folder of `p` that is not in the index.
    let new_folder = |p: &str| folders(p).into_iter().find(|d| !in_index(d));
    let has_ignored = |d: &str| st.ignored.iter().any(|i| i.starts_with(&format!("{d}/")));
    let mut out = BTreeSet::new();
    if !only_ignored {
        for f in &st.untracked {
            match new_folder(f) {
                None => {
                    out.insert(f.clone());
                }
                Some(d) if dirs => {
                    out.insert(if with_ignored || !has_ignored(&d) { format!("{d}/") } else { f.clone() });
                }
                Some(_) => {}
            }
        }
    }
    if with_ignored || only_ignored {
        for i in &st.ignored {
            match new_folder(i) {
                None => {
                    out.insert(i.clone());
                }
                Some(d) if dirs => {
                    let whole = if only_ignored {
                        folders(i).into_iter().find(|f| !in_index(f) && rules.ignored(f, true))
                    } else {
                        Some(d)
                    };
                    out.insert(whole.map(|f| format!("{f}/")).unwrap_or_else(|| i.clone()));
                }
                Some(_) => {}
            }
        }
    }
    // A path inside a folder that goes whole is not listed again.
    let all: Vec<String> = out.iter().cloned().collect();
    out.retain(|p| !all.iter().any(|d| d.ends_with('/') && d != p && p.starts_with(d.as_str())));
    out
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn saving_a_link_includes_only_tracked_nonquiet_names() {
        let root = std::env::temp_dir().join(format!("layr-save-linked-{}", crate::ids::new_id()));
        let (scan, index) = (root.join("scan"), root.join("index"));
        std::fs::create_dir_all(&scan).unwrap();
        std::fs::create_dir_all(&index).unwrap();
        std::fs::write(scan.join("first"), "data").unwrap();
        for name in ["tracked", "quiet", "untracked"] {
            std::fs::hard_link(scan.join("first"), scan.join(name)).unwrap();
        }
        for name in ["first", "tracked", "quiet"] {
            std::fs::write(index.join(name), "old").unwrap();
        }
        let mut paths = BTreeSet::from(["first".to_string()]);
        let quiet = BTreeSet::from(["quiet".to_string()]);
        include_linked_tracked(&scan, &index, &mut paths, &quiet).unwrap();
        assert_eq!(paths, BTreeSet::from(["first".to_string(), "tracked".to_string()]));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn line() -> Line {
        Line { id: "id".into(), name: "topic".into(), head: "state".into(), owner: 0, machine: "machine".into() }
    }

    #[test]
    fn default_json_keeps_empty_sections() {
        let line = line();
        let st = Status::default();
        let options = StatusOptions { overlaps: StatusOverlaps::Include, ignored: StatusIgnored::Include };
        let output = StatusJson::new(&line, &st, &[], &[], &options);
        assert_eq!(
            serde_json::to_string(&output).unwrap(),
            r#"{"conflicts":[],"head":"state","ignored":[],"line":"topic","line_id":"id","overlaps":[],"staged":[],"unstaged":[],"untracked":[]}"#
        );
    }

    #[test]
    fn default_json_keeps_nonempty_nested_key_order() {
        let line = line();
        let st = Status {
            conflicts: vec![
                Conflict::new("shared.txt", crate::model::ConflictKind::Content, crate::model::ConflictSides::Unrecorded),
                Conflict::new(
                    "other.txt",
                    crate::model::ConflictKind::Content,
                    crate::model::ConflictSides::Recorded {
                        base: layr_types::StateId::parse("01a12290-0000-7000-8000-000000000001").unwrap(),
                        ours: layr_types::StateId::parse("01a12290-0000-7000-8000-000000000002").unwrap(),
                        theirs: layr_types::StateId::parse("01a12290-0000-7000-8000-000000000003").unwrap(),
                    },
                ),
            ],
            ..Status::default()
        };
        let overlaps = [Overlap { path: "shared.txt".into(), line: "other".into(), owner: 0, changed_at: 0 }];
        let options = StatusOptions { overlaps: StatusOverlaps::Include, ignored: StatusIgnored::Include };
        let output = StatusJson::new(&line, &st, &[], &overlaps, &options);
        assert_eq!(
            serde_json::to_string(&output).unwrap(),
            r#"{"conflicts":[{"kind":"content","path":"shared.txt"},{"base":"01a12290-0000-7000-8000-000000000001","kind":"content","ours":"01a12290-0000-7000-8000-000000000002","path":"other.txt","theirs":"01a12290-0000-7000-8000-000000000003"}],"head":"state","ignored":[],"line":"topic","line_id":"id","overlaps":[{"changed_at":0,"line":"other","owner":0,"path":"shared.txt"}],"staged":[],"unstaged":[],"untracked":[]}"#
        );
    }

    #[test]
    fn status_help_lists_opt_outs() {
        assert!(crate::cmd::HELP.contains("status [--json] [--no-renames] [--no-overlaps] [--no-ignored]"));
    }

    #[test]
    fn json_opt_outs_omit_only_requested_sections() {
        let line = line();
        let st = Status {
            ignored: vec!["debug.log".into()],
            untracked: vec!["new.txt".into()],
            conflicts: vec![Conflict::new(
                "shared.txt",
                crate::model::ConflictKind::Content,
                crate::model::ConflictSides::Unrecorded,
            )],
            ..Status::default()
        };
        let overlaps = [Overlap { path: "shared.txt".into(), line: "other".into(), owner: 0, changed_at: 0 }];
        for radar in [StatusOverlaps::Include, StatusOverlaps::Skip] {
            for ignored in [StatusIgnored::Include, StatusIgnored::Omit] {
                let options = StatusOptions { overlaps: radar, ignored };
                let output = StatusJson::new(&line, &st, &[], &overlaps, &options);
                let json = serde_json::to_string(&output).unwrap();
                assert_eq!(json.contains(r#""overlaps":"#), radar == StatusOverlaps::Include);
                assert_eq!(json.contains(r#""ignored":"#), ignored == StatusIgnored::Include);
                assert!(json.contains(r#""conflicts":[{"kind":"content","path":"shared.txt"}]"#));
                assert!(json.contains(r#""untracked":["new.txt"]"#));
                assert!(!json.contains(r#""ignored":null"#));
                assert!(!json.contains(r#""overlaps":null"#));
            }
        }
        assert_eq!(st.ignored, ["debug.log"]);
        assert_eq!(st.untracked, ["new.txt"]);
    }

    #[test]
    fn json_path_filters_apply_with_opt_outs() {
        let line = line();
        let st = Status { ignored: vec!["debug.log".into()], untracked: vec!["new.txt".into()], ..Status::default() };
        let options = StatusOptions { overlaps: StatusOverlaps::Skip, ignored: StatusIgnored::Include };
        let output = StatusJson::new(&line, &st, &["new.txt".into()], &[], &options);
        assert_eq!(
            serde_json::to_string(&output).unwrap(),
            r#"{"conflicts":[],"head":"state","ignored":[],"line":"topic","line_id":"id","staged":[],"unstaged":[],"untracked":["new.txt"]}"#
        );
    }
}

#[cfg(test)]
mod patch_identity_tests {
    use super::*;

    #[test]
    fn patch_validation_and_application_resolve_the_caller_once() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-patch-identity-{}", crate::ids::new_id()));
        std::fs::create_dir_all(&root)?;
        let result = (|| -> Result<()> {
            let work = root.join("work");
            std::fs::create_dir(&work)?;
            std::fs::write(work.join("file"), b"old\n")?;
            let ctx = Ctx {
                store: crate::store::Store::open(&root.join("store"))?,
                caller: crate::ctx::Caller::from_uid(rustix::process::geteuid().as_raw()),
                cwd: work.clone(),
                env: Default::default(),
                out: std::cell::RefCell::new(Box::new(std::io::sink())),
                author: Default::default(),
                captures: Default::default(),
            };
            let patch = b"diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
            let before = crate::privs::IDENTITY_LOOKUPS.with(|lookups| lookups.get());
            run_git_apply(&ctx, &work, patch, &["--check".into()], ctx.caller.uid)?;
            assert_eq!(std::fs::read(work.join("file"))?, b"old\n");
            run_git_apply(&ctx, &work, patch, &[], ctx.caller.uid)?;
            assert_eq!(std::fs::read(work.join("file"))?, b"new\n");
            assert_eq!(crate::privs::IDENTITY_LOOKUPS.with(|lookups| lookups.get()) - before, 1);
            Ok(())
        })();
        std::fs::remove_dir_all(root)?;
        result
    }
}
