//! save, undo, op log, try, gc, fsck, reindex, init, projects, config, cache.

pub(crate) use crate::project_config::set_config;
pub(crate) use crate::try_run::try_command;
pub(crate) use crate::try_run::with_try_copy;

use super::{exit, here};
use crate::args::{parse, Spec};
pub(crate) use crate::byte_size::human_size;
use crate::changes;
use crate::ctx::Ctx;
use crate::fsutil;
use crate::ids;
use crate::model::{Line, LineChange, Record, StateKind};
use crate::repo::{skip_path, Repo};
pub(crate) use crate::retention::{drop_trees, overlay_named_states};
use crate::revs;
use crate::store::Project;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn operation_name(op: &str) -> String {
    let (name, suffix) = op.split_once('.').unwrap_or((op, ""));
    let name = match name {
        "commit" => "state",
        "stash" => "park",
        "cherry-pick" => "pick",
        "rebase" => "replay",
        "revert" => "invert",
        _ => name,
    };
    if suffix.is_empty() {
        name.to_string()
    } else {
        format!("{name}.{suffix}")
    }
}

/// `save --overlays --save-back <line>` (docs/ci-trust.md): the caches of the current line go to the save-back line of
/// `<line>` (`<line>.checks-<os>-<arch>`), as a passing `checks run` gives them back, with the head of the current
/// line as their source state. No source state is made, so a cache writer machine (a CI job) may run it.
fn save_back(ctx: &Ctx, a: &crate::args::Parsed, target: &str) -> Result<i32> {
    if !a.has("--caches") {
        return Err(exit(2, "--save-back saves the parts of overlays: use it with --overlays"));
    }
    if ["-m", "-F", "--amend", "--all-lines", "--cache", "--running", "--force"].iter().any(|f| a.has(f) || a.get(f).is_some()) {
        return Err(exit(2, "--save-back takes only --overlays, --json and -q"));
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Err(exit(1, "--save-back needs Linux or macOS"));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let h = here(ctx)?;
        let repo = &h.repo;
        let line = h.line()?.clone();
        repo.authorize_line(ctx, &line, crate::repo::LineOp::Save)?;
        if repo.p.db.line_by_name(target)?.is_none() {
            return Err(exit(1, format!("error: no line {target}")));
        }
        repo.prepare_cache_locations(&line)?;
        let (name, saved) = super::checks::save_back_caches(ctx, repo, target, &line.head, &repo.working(&line))?;
        if a.has("--json") {
            let caches: Vec<_> = saved
                .iter()
                .map(|(path, overlay, state)| serde_json::json!({"path":path,"overlay":overlay,"state":state}))
                .collect();
            outln!(ctx, "{}", serde_json::json!({"line": name, "source": line.head, "caches": caches}));
        } else if !a.has("-q") {
            if saved.is_empty() {
                outln!(ctx, "no cache folder to save");
            }
            for (path, overlay, state) in &saved {
                outln!(ctx, "{path}: overlay {overlay} {} on {name}", ids::short(state));
            }
        }
        Ok(0)
    }
}

pub fn save(ctx: &Ctx, args: &[String]) -> Result<i32> {
    #[cfg(debug_assertions)]
    let expected = std::env::var("LAYR_TEST_SAVE_EXPECTED_HEAD").ok();
    #[cfg(not(debug_assertions))]
    let expected: Option<String> = None;
    save_expected_head(ctx, args, expected.as_deref())
}

/// Save a cache only if the line still has the head used by the build.
pub(crate) fn save_expected_head(ctx: &Ctx, args: &[String], expected_head: Option<&str>) -> Result<i32> {
    let args = &super::overlay_args("save", args, &[("--caches", "--overlays"), ("--cache", "--folder")])?;
    let spec = Spec::new()
        .value("-m|--message")
        .value("--note")
        .value("-F|--file")
        .flag("-a|--all")
        .flag("-A")
        .flag("--amend")
        .flag("--allow-empty")
        .flag("--no-verify|-n")
        .flag("-v|--verbose")
        .flag("--no-edit")
        .flag("--allow-conflict-markers")
        .value("--author")
        .flag("-s|--signoff")
        .flag("--running")
        .flag("--force")
        .flag("--caches")
        .value("--cache")
        .flag("--all-lines")
        .value("--save-back")
        .value("--keep")
        .value("--to")
        .flag("--json")
        .flag("-q|--quiet");
    let a = parse(&spec, args)?;
    // A save takes the index, never paths: a path here would be ignored, and a private change could go
    // where the user did not mean it.
    if !a.pos.is_empty() || !a.paths.is_empty() {
        return Err(exit(128, "fatal: layr save takes no paths: stage them with 'layr add <paths>', then 'layr save -m <message>'"));
    }
    // The layer of a named save (docs/overlays.md section 1, write rule); an automatic state has none.
    if a.has("--to") && !(a.has("-m") || a.has("-F")) {
        return Err(exit(2, "--to names the layer of a named save: use it with -m <message>"));
    }
    if let Some(name) = a.get("--keep") {
        valid_keep_name(name)?;
        if a.has("--all-lines") || a.has("--caches") || a.has("-m") || a.has("-F") || a.has("--amend") {
            return Err(exit(2, "--keep names one automatic state: use it without -m, --amend, --all-lines and --overlays"));
        }
    }
    let named = a.has("-m") || a.has("-F") || a.has("--amend");
    if (a.has("-a") || a.has("-A")) && !named {
        return Err(exit(2, "Use --all-lines to save automatic states of all lines, or use -a or -A with layr save -m <message>."));
    }
    if let Some(target) = a.get("--save-back") {
        return save_back(ctx, &a, target);
    }
    if named {
        return super::work::commit(ctx, args);
    }
    if ["--allow-empty", "--no-verify", "-v", "--no-edit", "--author", "-s"].iter().any(|flag| a.has(flag)) {
        return Err(exit(2, "These options require a named state. Use 'layr save -m <message>'."));
    }
    // `--json`: one object per line on stdout; notes that the text prints go to stderr.
    let json = a.has("--json");
    let note = |msg: String| {
        if json {
            eprintln!("{msg}");
        } else if !a.has("-q") {
            outln!(ctx, "{msg}");
        }
    };
    let h = here(ctx)?;
    let repo = &h.repo;
    // Virtual lines save their upper layer; cache overlays still require folder lines.
    #[cfg(target_os = "macos")]
    let virtual_line = |l: &Line| crate::views::of(repo, l).is_some();
    #[cfg(not(target_os = "macos"))]
    let virtual_line = |_: &Line| false;
    let lines: Vec<Line> = if a.has("--all-lines") {
        repo.require(ctx, "line.manage")?;
        repo.lines()?.into_iter().filter(|l| repo.working(l).exists()).collect()
    } else {
        let l = h.line()?.clone();
        vec![l]
    };
    let msg = a.get("--note").unwrap_or("").to_string();
    // `--cache <path>` (repeatable) saves only the named cache paths. A big cache (build output)
    // costs a minute to save.
    let only: Vec<String> = a.all("--cache").iter().map(|p| p.trim_matches('/').to_string()).collect();
    if !only.is_empty() && !a.has("--caches") {
        return Err(exit(2, "--folder selects a folder overlay for --overlays."));
    }
    // Folders that a process uses (or that changed while copied): refused, the others go on.
    let mut refusals: Vec<String> = Vec::new();
    for l in lines {
        repo.authorize_line(ctx, &l, crate::repo::LineOp::Save)?;
        if virtual_line(&l) && a.has("--caches") {
            return Err(exit(2, "cache overlays require a folder line (docs/views.md)"));
        }
        // Keep cache preparation and publication in the same line operation as follow and other hooks.
        let _cache_lock = if a.has("--caches") { Some(repo.cache_build_lock(&l)?) } else { None };
        #[cfg(target_os = "macos")]
        let _lifecycle = if virtual_line(&l) { Some(crate::views::lifecycle_lock(repo, &l)?) } else { None };
        let line_lock = repo.line_lock(&l)?;
        let l = repo.line(&l.id)?;
        if a.has("--caches") {
            repo.authorize_line(ctx, &l, crate::repo::LineOp::Save)?;
        }
        let mut prepared = None;
        let mut recorded = crate::source_times::Recorded::default();
        if a.has("--caches") {
            // A cache copy that a later cache fails to make leaves the earlier ones in the work folder.
            repo.hold(repo.pin(&[&l.head, &repo.save_base(&l)?])?);
            let refused = match prepare_caches(ctx, repo, &l, &only) {
                Ok((r, made)) => {
                    recorded = made;
                    r
                }
                Err(e) => {
                    repo.discard_prepared();
                    return Err(e);
                }
            };
            // The snapshot of the folder and its compare with the head, before the lock (#194).
            prepared = match prepared_caches_state(ctx, repo, &l, &msg, &only, &refused) {
                Ok(p) => p,
                Err(e) => {
                    repo.discard_prepared();
                    return Err(e);
                }
            };
        }
        // Test barrier after cache preparation and before publication.
        if a.has("--caches") {
            if let Some(root) = std::env::var_os("LAYR_TEST_CACHE_SAVE_BARRIER") {
                let root = std::path::PathBuf::from(root);
                std::fs::write(root.join("ready"), b"ready")?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while !root.join("release").exists() {
                    anyhow::ensure!(std::time::Instant::now() < deadline, "cache save test barrier timed out");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
        let (_lock, automatic) = if !a.has("--caches") {
            let (lock, _, outcome, _) = repo.save_prepared(
                ctx,
                &l.id,
                &line_lock,
                crate::repo::SaveMode::Automatic { message: msg.clone(), running: a.has("--running"), force: a.has("--force") },
            )?;
            let state = match outcome {
                crate::repo::PublishOutcome::Saved(state) => Some(state),
                crate::repo::PublishOutcome::Unchanged(_) => None,
                crate::repo::PublishOutcome::Stale => unreachable!("foreground save retries stale preparation"),
            };
            (lock, state)
        } else {
            // Test hook (tests/t128-caches-prepare.sh): wait after the prepare step, so a test can
            // change the folder before the lock.
            if let Some(ms) = std::env::var("LAYR_TEST_SAVE_PAUSE_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            let lock = match line_lock.lock(&repo.p) {
                Ok(lock) => lock,
                Err(e) => {
                    repo.discard_prepared_caches(prepared);
                    return Err(e);
                }
            };
            (lock, None)
        };
        let l = repo.line(&l.id)?;
        if expected_head.is_some_and(|expected| expected != l.head) {
            repo.discard_prepared_caches(prepared.take());
            repo.discard_prepared();
            bail!("line {} moved before the cache save", l.name);
        }
        if a.has("--caches") && !virtual_line(&l) {
            crate::repo::recover_cache_replacements(&repo.working(&l))?;
        }
        let (mut caches, mut versioned) = if a.has("--caches") { repo.line_cache_paths(&l)? } else { Default::default() };
        if !only.is_empty() {
            if let Some(missing) = only.iter().find(|o| !caches.contains(o) && !versioned.contains(o)) {
                repo.discard_prepared_caches(prepared.take());
                return Err(exit(1, format!("error: '{missing}' is no cache path of the line (see layr overlay list)")));
            }
            caches.retain(|p| only.contains(p));
            versioned.retain(|p| only.contains(p));
            if caches.is_empty() && versioned.is_empty() {
                repo.discard_prepared_caches(prepared.take());
                return Err(exit(
                    1,
                    format!("error: '{}' is no cache path of the line (see layr overlay list)", only.join("', '")),
                ));
            }
        }
        if a.has("--caches") {
            // A folder that an interrupted prune left damaged is not saved until a prune of it succeeds; one that the
            // save names (`--folder`) is a refusal: the requested save did not happen.
            let damaged = repo.damaged_folders(&l)?;
            for p in caches.iter().filter(|p| damaged.contains(*p)) {
                let msg = format!("{p}: skipped: damaged by an interrupted prune; run layr save --overlays again to prune it");
                if only.is_empty() {
                    note(msg)
                } else {
                    refusals.push(msg)
                }
            }
            caches.retain(|p| !damaged.contains(p));
        }
        let st = if a.has("--caches") {
            // A cache folder that a tool made again as a plain folder becomes a cache first, so
            // its files stay out of the state. A folder with versioned files is no cache; one
            // that an older layr made a cache becomes a plain folder again, so the state keeps
            // its files.
            for p in &versioned {
                match repo.uncache_line(&l, p) {
                    Ok(again) => note(format!("{p}: {}", if again { VERSIONED_AGAIN } else { VERSIONED })),
                    Err(e) => refuse(e, &mut refusals)?,
                }
            }
            let mut refused = Vec::new();
            for p in &caches {
                if let Err(e) = repo.convert_line_cache(&l, p) {
                    refuse(e, &mut refusals)?;
                    refused.push(p.clone());
                }
            }
            caches.retain(|p| !refused.contains(p));
            Some(repo.caches_state(&_lock, ctx, &l, &msg, a.has("--running"), &caches, prepared.take())?)
        } else {
            automatic
        };
        if let Some(name) = a.get("--keep") {
            // An unchanged folder makes no state: the keep then holds the state equal to the folder.
            let kept = match &st {
                Some(s) => s.id.clone(),
                None => repo.save_base(&l)?,
            };
            repo.p.lock_or_borrow()?.write(|tx| tx.keep_set(&l.id, name, &kept))?;
        }
        let mut overlays = Vec::new();
        let saved = st.is_some();
        let state = match st {
            Some(s) => {
                if a.has("--caches") {
                    // Caches saved on a protected line may warm other users' lines.
                    let shared = repo.policy().rule_for(&l.name).is_some();
                    // The line's caches as cache overlays (docs/cache-overlays.md): new lines from
                    // this line take them, whatever state the line's name selects.
                    for (p, name, id) in repo.save_cache_overlays(&_lock, ctx, &l, &caches, shared, &s.id, &recorded)? {
                        if json {
                            overlays.push(serde_json::json!({"path": p, "overlay": name, "state": id, "short": ids::short(&id)}));
                        } else if !a.has("-q") {
                            outln!(ctx, "{p}: overlay {name} {}", ids::short(&id));
                        }
                    }
                    // Retention when caches are made, not only in gc: no daemon has to run.
                    trash_excess_caches(&repo.p)?;
                }
                s.id
            }
            // The state that equals the working content, in the format of a new state.
            None => repo.save_base(&l)?,
        };
        if json {
            let line = super::work::line_json(&l);
            outln!(
                ctx,
                "{}",
                serde_json::json!({"saved": saved, "state": state, "short": ids::short(&state), "line": line, "overlays": overlays})
            );
        } else if !a.has("-q") {
            outln!(ctx, "{} {}", l.name, ids::display(&state));
        }
        // Layers and snapshots that the save did not take (an unchanged folder, or --force).
        repo.discard_prepared();
    }
    if !refusals.is_empty() {
        return Err(exit(1, refusals.join("\n")));
    }
    Ok(0)
}

/// Keep the message of a folder that a process uses (the other folders go on). Other errors stop the save.
fn refuse(e: anyhow::Error, refusals: &mut Vec<String>) -> Result<()> {
    if e.downcast_ref::<crate::repo::CacheRefused>().is_none() {
        return Err(e);
    }
    refusals.push(e.to_string());
    Ok(())
}

/// A cache folder that a tool made as a plain folder becomes a cache by a copy of all its files,
/// and on APFS a snapshot copies every file too: a save with caches took a minute under the
/// store lock for build output. This does both before the lock, for the selected caches (`only`:
/// `--cache`): the plain folder becomes a cache, then (APFS) one copy for the state's cache (none
/// when the head already has it) and one for the cache overlay. Under the lock a conversion finds
/// a cache already, a snapshot takes a copy with one rename, and unused copies go to the trash.
/// The files of a cache are build output: a copy from a moment before the lock is as good.
/// Prepare the copies of the line's caches before the lock; `only` (empty: all) names the paths.
/// Returns the cache paths that it refused (a process uses them), and the receipts that it recorded.
fn prepare_caches(ctx: &Ctx, repo: &Repo, l: &Line, only: &[String]) -> Result<(Vec<String>, crate::source_times::Recorded)> {
    repo.prepare_cache_locations(l)?;
    #[cfg(target_os = "macos")]
    if let Err(e) = cleanup_abandoned_cache_copies(repo) {
        eprintln!("layr: abandoned cache copies remain until the next cache save: {e:#}");
    }
    let w = repo.working(l);
    let mut ready = Vec::new();
    let mut refused = Vec::new();
    for p in repo.line_cache_paths(l)?.0 {
        if !only.is_empty() && !only.contains(&p) {
            continue;
        }
        if let Err(e) = repo.convert_line_cache(l, &p) {
            // A refused folder is refused again under the lock, where the save reports it.
            if e.downcast_ref::<crate::repo::CacheRefused>().is_none() {
                return Err(e);
            }
            refused.push(p);
            continue;
        }
        // A damaged folder is repaired first. No prune here: only a build that succeeded names what a folder needs
        // (docs/cache-overlays.md, section 19).
        repo.repair_cache_folder(ctx, l, &p);
        ready.push(p);
    }
    // The source times that the caches saw go with them (docs/cache-overlays.md, section 20). A failure stops the
    // save: a receipt of an earlier build that stays would describe this output.
    let recorded = repo.capture_receipts(l, &ready)?;
    // The copy of each cache folder that the overlay save takes under the lock is made here, before it.
    for p in &ready {
        let cp = repo.cache_dir(l, &w, p)?;
        if !recorded.read_only(&cp) && crate::fs::host().namespace.managed(&cp) {
            repo.prepare_capture(&cp)?;
        }
    }
    Ok((refused, recorded))
}

/// A killed APFS cache save can leave its prepared snapshots in the project work folder.
/// Only copies with the exact generated name and a creator known to have exited can go.
#[cfg(target_os = "macos")]
fn cleanup_abandoned_cache_copies(repo: &Repo) -> Result<()> {
    use anyhow::Context;
    let dir = repo.p.work_dir();
    let mut moved = false;
    for entry in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((id, _)) = name.strip_prefix("prepared-").and_then(|n| n.rsplit_once('.')) else {
            continue;
        };
        if !crate::model::is_uuid(id) || crate::store::creator_gone(name) != Some(true) || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        repo.p.trash(&path).with_context(|| format!("remove abandoned cache copy {}", path.display()))?;
        moved = true;
    }
    if moved {
        crate::store::kick_trash(&repo.p.trash_dir()?);
    }
    Ok(())
}

/// The cache paths that `save --overlays` gives `caches_state` under the lock, read before it:
/// the cache paths of the line (or `only`), without damaged and refused folders. Then the
/// state of the folder (`Repo::prepare_caches_state`).
fn prepared_caches_state(
    ctx: &Ctx,
    repo: &Repo,
    l: &Line,
    msg: &str,
    only: &[String],
    refused: &[String],
) -> Result<Option<crate::repo::PreparedCaches>> {
    let damaged = repo.damaged_folders(l)?;
    let caches: Vec<String> = repo
        .line_cache_paths(l)?
        .0
        .into_iter()
        .filter(|p| (only.is_empty() || only.contains(p)) && !damaged.contains(p) && !refused.contains(p))
        .collect();
    repo.prepare_caches_state(ctx, l, msg, &caches)
}

/// Undo the newest operation of the given kinds on a line.
pub fn undo_last_of(ctx: &Ctx, repo: &Repo, line: &Line, ops: &[&str]) -> Result<i32> {
    for r in repo.p.db.records(500)? {
        if r.lines.contains_key(&line.id) && ops.contains(&r.op.as_str()) && !repo.p.db.undone(&r.id)? {
            return undo_record(ctx, repo, &r.id, false);
        }
    }
    Err(exit(1, format!("error: no {} to undo", ops.join(" or "))))
}

const NOT_UNDOABLE: &[&str] = &[
    "line.adopt",
    "machine.trust",
    "save.caches",
    "save.layers",
    "check",
    "attest",
    "gc",
    "machine",
    "project",
    "export",
    "import",
    "mirror",
    "slot",
    "group.create",
    "group.add",
    "group.accept",
    "merge.candidate",
    "approve",
    "approve.withdraw",
    "rebase.step",
    "remote.ref",
    "config",
    "overlay.create",
    "overlay.use",
    // Review records have their own reverse commands (comment unresolve, react --remove, review cancel).
    "comment.resolve",
    "comment.unresolve",
    "reaction.add",
    "reaction.remove",
    "review.request",
    "review.cancel",
    // A comment stays in the log; the read model keeps it after an undo.
    "comment",
    // Change records have their own reverse commands (change edit, change reopen, change close); a change number
    // and the numbering role are written by the numbering machine, often inside another command (change list).
    "change.edit",
    "change.close",
    "change.reopen",
    "change.number",
    "change.number.authority",
];

/// True when `layr undo` reverses the operation. An automatic save is one only when it names the
/// working state it changes from (`working_before`); saves made before that have none.
fn undoable(r: &Record) -> bool {
    match r.op.as_str() {
        "save" => r.data.get("working_before").is_some(),
        op => !NOT_UNDOABLE.contains(&op),
    }
}

pub fn undo(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().flag("-f|--force").flag("-n|--dry-run");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    let id = match a.pos.first() {
        Some(x) => find_record(repo, x)?,
        None => {
            // The newest operation of this caller (user and session label) in the project.
            let session = ctx.session();
            let mut found = None;
            for r in repo.p.db.records(5000)? {
                let local = r.lines.keys().all(|lid| {
                    repo.p
                        .db
                        .line_by_id(lid)
                        .ok()
                        .flatten()
                        .is_some_and(|l| repo.working(&l).exists() || super::park::is_parked(&l.name))
                        || r.op == "line.delete"
                });
                if r.actor.uid == ctx.caller.uid
                    && r.actor.session == session
                    && local
                    && undoable(&r)
                    && !repo.p.db.undone(&r.id)?
                {
                    found = Some(r.id.clone());
                    break;
                }
            }
            found.ok_or_else(|| exit(1, "error: nothing to undo"))?
        }
    };
    if a.has("-n") {
        let r = repo.p.db.record(&id)?.unwrap();
        outln!(ctx, "would undo {} {} ({})", short_op(&r.id), operation_name(&r.op), fmt_time(r.time));
        return Ok(0);
    }
    undo_record(ctx, repo, &id, a.has("-f"))
}

fn find_record(repo: &Repo, prefix: &str) -> Result<String> {
    for r in repo.p.db.records(100000)? {
        if short_op(&r.id).starts_with(prefix) || r.id.starts_with(prefix) || ids::display(&r.id).starts_with(prefix) {
            return Ok(r.id);
        }
    }
    Err(exit(128, format!("fatal: no operation {prefix}")))
}

fn short_op(id: &str) -> String {
    ids::display(id)[..12].to_string()
}

fn fmt_time(ms: i64) -> String {
    super::history::fmt_date(ms, "iso")
}

pub fn undo_record(ctx: &Ctx, repo: &Repo, id: &str, force: bool) -> Result<i32> {
    let r = repo.p.db.record(id)?.ok_or_else(|| exit(128, "fatal: unknown operation"))?;
    if r.op == "export" {
        return Err(exit(1, "error: a push cannot be undone here: the state is on the remote. Run invert ('layr invert <state>' then 'layr git push')."));
    }
    if !undoable(&r) {
        return Err(exit(1, format!("error: operation '{}' has nothing to undo", operation_name(&r.op))));
    }
    // An operation with lines is undoable while its undo entry is in the undo.ops ring of its
    // lines (docs/ownership.md). Past the ring, its states may be freed: say so, do not guess.
    let ord = crate::db::owners::record_ord(&r);
    let entries = crate::db::owners::undo_entries(&r, &ord);
    if !entries.is_empty() {
        let mut in_ring = false;
        for (holder, _) in &entries {
            in_ring |= repo.p.db.holder_exists("undo", holder)?;
        }
        if !in_ring {
            let past = if r.op == "line.delete" {
                format!(
                    "the newest {} deleted lines (undo.deleted)",
                    repo.p.config_u64("undo.deleted", crate::db::owners::UNDO_DELETED_DEFAULT as u64)
                )
            } else {
                format!(
                    "the newest {} operations of its line (undo.ops)",
                    repo.p.config_u64("undo.ops", crate::db::owners::UNDO_OPS_DEFAULT as u64)
                )
            };
            return Err(exit(1, format!("error: cannot undo: operation {} is past {past}", ids::short(&r.id))));
        }
    }
    // The states that the undo reads stay on disk while it runs (every line's entry of the record).
    let named: Vec<String> =
        crate::db::owners::undo_entries(&r, &crate::db::owners::record_ord(&r)).into_iter().flat_map(|(_, v)| v).collect();
    let named: Vec<&str> = named.iter().map(String::as_str).collect();
    repo.hold(repo.pin(&named)?);
    if r.op == "save" {
        return undo_save(ctx, repo, &r, force);
    }
    // Permissions: undo changes every line the operation changed, so the caller must be allowed
    // to change each of them. An operation without lines (tags, groups) needs the admin or the
    // user who made it.
    for (lid, ch) in &r.lines {
        let owner = repo.p.db.line_by_id(lid)?.map(|l| l.owner).or(ch.before().map(|b| b.owner)).unwrap_or(0);
        let probe = Line {
            id: lid.clone(),
            name: ch.before().or(ch.after()).map(|s| s.name.clone()).unwrap_or_default(),
            head: String::new(),
            owner,
            machine: String::new(),
        };
        repo.authorize_line(ctx, &probe, crate::repo::LineOp::Rewrite)?;
    }
    if r.lines.is_empty() && !repo.is_admin(ctx) && r.actor.uid != ctx.caller.uid {
        return Err(exit(1, "permission denied: only the project admin or the user who made it can undo this operation"));
    }
    let _queue_lock = if r.data.get("queue_change").is_some() { Some(super::queue::require_lock(repo)?) } else { None };
    let r2 = undo_locked(ctx, repo, &r, force);
    repo.discard_prepared();
    r2
}

/// Undo an automatic save: the working folder goes back to the state that the save changed from.
/// The head, the stage and the paths that later work changed stay. The undo record keeps the head,
/// so a later undo of it redoes the save.
fn undo_save(ctx: &Ctx, repo: &Repo, r: &Record, force: bool) -> Result<i32> {
    let lid = r.data["line"].as_str().unwrap_or("").to_string();
    let head = r.data["head"].as_str().unwrap_or("").to_string();
    let before = r.data["working_before"].as_str().unwrap_or("").to_string();
    let after = r.data["working_after"].as_str().unwrap_or("").to_string();
    let probe = repo.p.db.line_by_id(&lid)?.ok_or_else(|| exit(1, "error: the line of this save no longer exists"))?;
    repo.authorize_line(ctx, &probe, crate::repo::LineOp::Rewrite)?;
    // The line lock covers the folder; the project lock covers the save before it and the record.
    let _line_lock = repo.line_lock(&probe)?;
    if repo.p.db.line_by_name(&probe.name)?.map(|l| l.id) != Some(lid.clone()) {
        return Err(exit(1, "error: the line of this save no longer exists"));
    }
    let line = repo.line(&lid)?;
    if !force && line.head != head {
        return Err(exit(
            1,
            "error: the line changed after this operation; undo the later operations first (layr op log), or use --force",
        ));
    }
    for s in [&before, &after] {
        repo.state_src(s).map_err(|e| exit(1, format!("error: cannot undo, no file changed: {e:#}")))?;
    }
    let (_commit, wb) = repo.save_working(ctx, &line, &_line_lock, "before undo")?;
    drop(_commit);
    if let Err(e) = revert_working(repo, &line, &before, &after, force) {
        super::work::put_back(repo, &line, wb.as_deref());
        return Err(e);
    }
    let mut rec = crate::model::DraftRecord::new("undo");
    rec.data = serde_json::json!({"undo": r.id, "op": r.op, "keep_stage": true});
    let now = repo.line_state(&line, &line.head);
    rec.lines.insert(
        lid.clone(),
        LineChange {
            transition: crate::model::LineTransition::Move { before: now.clone(), after: now },
            working_before: wb.clone(),
            working_after: Some(before),
        },
    );
    let head0 = line.head.clone();
    let done = match repo.commit_line(&_line_lock, &line, &head0, |locked, _| repo.commit_record(locked, ctx, rec)) {
        Ok(done) => done,
        Err(e) => {
            if matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
                super::work::put_back(repo, &line, wb.as_deref());
            }
            return Err(e.into());
        }
    };
    crate::gitbridge::sync_store_access(repo)?;
    outln!(
        ctx,
        "Undid {} {} ({}); undo it with 'layr undo {}'",
        short_op(&r.id),
        operation_name(&r.op),
        fmt_time(r.time),
        short_op(&done.id)
    );
    Ok(0)
}

/// Revert the working changes of an operation (from `after` to `before`). Only what the operation
/// changed goes back: a path that later work changed keeps its content.
fn revert_working(repo: &Repo, line: &Line, before: &str, after: &str, force: bool) -> Result<()> {
    // A fast line: the two states as objects. A folder of a state that only the object store
    // holds would be written in full, and two such folders share no data, so the comparison read
    // every file (minutes for the Linux tree). The scan of a fast line has its objects too.
    #[cfg(target_os = "linux")]
    if crate::views::fast_of(repo, line).is_some() {
        if let (Ok(a @ crate::repo::Snap::Objects(_)), Ok(b @ crate::repo::Snap::Objects(_))) =
            (repo.state_src(after), repo.state_src(before))
        {
            let cur = repo.scan(line)?;
            let later: BTreeSet<String> = changes::file_changes(&a, &cur.path)?
                .into_iter()
                .flat_map(|c| [Some(c.path().clone()), c.old_path().cloned()])
                .flatten()
                .collect();
            repo.apply_delta(&a, &b, &repo.working(line), repo.own(line), &later, force)?;
            return Ok(());
        }
    }
    // An automatic state of the view of an overlay keeps the working content in that overlay's store.
    let (after_root, after_full) = repo.working_source(line, after)?;
    let (before_root, before_full) = repo.working_source(line, before)?;
    if after_full != before_full {
        return restore_working(repo, line, before);
    }
    let cur = repo.scan(line)?;
    let later: BTreeSet<String> = changes::file_changes(&after_root, &cur.path)?
        .into_iter()
        .flat_map(|c| [Some(c.path().clone()), c.old_path().cloned()])
        .flatten()
        .collect();
    repo.apply_delta(&after_root, &before_root, &repo.working(line), repo.own(line), &later, force)?;
    Ok(())
}

/// True when the undo of `r` only moves heads back and writes the working folders of lines that
/// exist under their names (`undo_locked`). Such an undo takes the line locks for its writes and the
/// project lock for its checks and its record. Any other undo keeps the project lock for all of it.
fn undo_in_place(repo: &Repo, r: &Record) -> bool {
    const OPS: &[&str] = &["save", "commit", "reset", "merge", "cherry-pick", "revert", "rebase", "restore", "clean"];
    if !OPS.contains(&r.op.as_str()) || r.lines.is_empty() {
        return false;
    }
    if ["ref_change", "queue_change", "overlays"].iter().any(|k| r.data.get(*k).is_some()) {
        return false;
    }
    r.lines.iter().all(|(lid, ch)| {
        let Some(before) = ch.before() else {
            return false;
        };
        match repo.p.db.line_by_id(lid) {
            Ok(Some(cur)) => {
                cur.name == before.name && repo.p.db.line_by_name(&cur.name).ok().flatten().is_some_and(|x| x.id == cur.id)
            }
            _ => false,
        }
    })
}

fn undo_locked(ctx: &Ctx, repo: &Repo, r: &Record, force: bool) -> Result<i32> {
    let _warnings = crate::fsutil::copy_retry_warnings();
    for attempt in 0..3 {
        if let Some(code) = try_undo_locked(ctx, repo, r, force, attempt)? {
            return Ok(code);
        }
    }
    bail!("line changed during undo preparation; retry the command")
}

fn try_undo_locked(ctx: &Ctx, repo: &Repo, r: &Record, force: bool, attempt: usize) -> Result<Option<i32>> {
    let in_place = undo_in_place(repo, r);
    // The lines of the undo, in id order, for their folders. An in-place undo takes the project lock
    // for its checks and its record only; any other undo keeps the project lock for all of it.
    let lines = r.lines.keys().map(|id| repo.p.db.line_by_id(id)).collect::<Result<Vec<_>>>()?;
    let leases = repo.p.line_leases(lines.into_iter().flatten().map(|l| (l.id, l.name)))?;
    // Restore undo's inputs before preparing any working save. On APFS the current
    // thin head may itself depend on the removed before head (an amend keeps a
    // sibling in history but can retain its storage as a layer base).
    let mut needed: Vec<String> = Vec::new();
    for ch in r.lines.values() {
        needed.extend(
            [ch.before().map(|b| b.head.clone()), ch.working_before.clone(), ch.working_after.clone()].into_iter().flatten(),
        );
    }
    needed.extend(["final_state", "staged_state"].iter().filter_map(|k| r.data.get(*k)?.as_str().map(str::to_string)));
    let unavailable = |e: anyhow::Error| {
        exit(
            1,
            format!(
                "error: cannot undo, no file changed: {e:#} (the newest {} operations of a line can be undone)",
                repo.p.config_u64("undo.ops", crate::db::owners::UNDO_OPS_DEFAULT as u64)
            ),
        )
    };
    // Keep inputs through the automatic saves, which can advance the undo ring.
    let _inputs = repo.pin(&needed.iter().map(String::as_str).collect::<Vec<_>>()).map_err(unavailable)?;
    for state in &needed {
        repo.state_src(state).map_err(unavailable)?;
    }
    // Keep every capture private until one project lock covers their publication
    // and the undo. A writer during the lock wait invalidates the content fence.
    let mut prepared = Vec::new();
    if !in_place {
        for lid in r.lines.keys() {
            let Some(line) = repo.p.db.line_by_id(lid)? else { continue };
            if repo.p.db.line_by_name(&line.name)?.is_none_or(|active| active.id != line.id) {
                continue;
            }
            let line = repo.localize(line)?;
            if !repo.setup_save(ctx, &line, true)? {
                return Ok(None);
            }
            let line = repo.line(lid)?;
            let mode = crate::repo::SaveMode::Automatic { message: "before undo".into(), running: false, force: false };
            match repo.prepare_save(ctx, &line, &leases, mode) {
                Ok(mut save) => {
                    if attempt == 2 {
                        // Keep the last running copy when a writer never settles, as save does.
                        save.accept_unsettled();
                    }
                    prepared.push((line, save));
                }
                Err(e) if e.is::<crate::repo::StalePreparation>() => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        crate::repo::save_barrier("undo")?;
    }
    let _lock = if in_place { None } else { Some(leases.lock(&repo.p)?) };
    let mut rec = crate::model::DraftRecord::new("undo");
    rec.data = serde_json::json!({"undo": r.id, "op": r.op});
    // An undo of an automatic save keeps the stage, and so does its undo.
    let keep_stage = r.data["keep_stage"].as_bool() == Some(true);
    if keep_stage {
        rec.data["keep_stage"] = serde_json::json!(true);
    }
    if let Some(value) = r.data.get("ref_change") {
        let ch: crate::model::RefChange = serde_json::from_value(value.clone())?;
        let current = repo.p.db.ref_value(&ch.name, ids::now_ms())?;
        if !force && current != ch.after {
            bail!("ref '{}' changed after this operation; undo the later operations first", ch.name);
        }
        if let Some(before) = &ch.before {
            repo.state_root(&before.target)?;
        }
        if r.data.get("queue_change").is_none() {
            super::refs::authorize_update(ctx, repo, &ch.name, current.as_ref(), ch.before.as_ref(), true)?;
        }
        let inverse = crate::model::RefChange { name: ch.name, before: current, after: ch.before };
        rec.data["ref_change"] = serde_json::to_value(inverse)?;
    }
    if let Some(value) = r.data.get("queue_change") {
        let change: crate::model::QueueChange = serde_json::from_value(value.clone())?;
        let current = repo.p.db.queue_entry(&change.id)?;
        if !force && current != change.after {
            bail!("queue entry '{}' changed after this operation", change.id);
        }
        if let Some(before) = &change.before {
            repo.state_root(&before.state)?;
        }
        rec.data["queue_change"] =
            serde_json::to_value(crate::model::QueueChange { id: change.id, before: current, after: change.before })?;
    }
    // A commit that changed overlays: their lines move back and the line shows their earlier
    // states again; the changes stay in the working folder, as for the shared set. The overlay
    // lines move only after every check of the undo passed.
    let mut overlay_back: Vec<(String, Line, String)> = Vec::new();
    let changed: Vec<String> = r
        .data
        .get("overlays")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    if !changed.is_empty() {
        if r.op != "commit" {
            return Err(exit(
                1,
                format!("error: undo of a {} that changed overlays is not available yet", operation_name(&r.op)),
            ));
        }
        let lid = r.data["line"].as_str().unwrap_or("").to_string();
        let line = repo.line(&lid)?;
        // The states that the save made on its overlays (`made`; layr before 0.44 wrote the whole
        // stack of the line instead).
        let made: Vec<crate::overlay::Layer> = match r.data.get("made") {
            Some(v) => serde_json::from_value(v.clone())?,
            None => serde_json::from_value::<Vec<crate::overlay::Layer>>(r.data["stack"]["layers"].clone())
                .unwrap_or_default()
                .into_iter()
                .filter(|l| changed.contains(&l.overlay))
                .collect(),
        };
        for l in &made {
            let o = repo.overlay_repo(&l.overlay)?;
            let parent = o
                .parents(&o.source_id(&l.state)?)?
                .first()
                .cloned()
                .ok_or_else(|| exit(1, "error: the overlay state has no parent"))?;
            let info = repo.need_overlay(&l.overlay)?;
            let Some(ol) = crate::overlay::find_overlay_line(&o.p.db, &info, &line)? else { continue };
            if ol.head != l.state && !force {
                return Err(exit(
                    1,
                    "error: the overlays of the line changed after this state; undo the later operations first, or use --force",
                ));
            }
            overlay_back.push((l.overlay.clone(), ol, parent));
        }
        rec.data["line"] = serde_json::json!(lid);
    }
    // Tags.
    match r.op.as_str() {
        "tag" => {
            rec.op = "tag.delete".into();
            rec.data = serde_json::json!({"name": r.data["name"], "state": r.data["state"], "undo": r.id});
        }
        "tag.delete" => {
            rec.op = "tag".into();
            rec.data = serde_json::json!({"name": r.data["name"], "state": r.data["state"], "undo": r.id});
        }
        "stash.drop" => {
            bail!(
                "a dropped park entry can be applied again with 'layr park apply {}'",
                r.data["state"].as_str().map(ids::short).unwrap_or_default()
            );
        }
        _ => {}
    }
    // Every check and every read of the undo runs before the first file changes: each line must
    // still be where the operation left it, and each state must load. A failure stops the undo
    // with no file changed; a state that a store remote holds comes back from it (`state_src`).
    let mut lines = Vec::new();
    for (lid, ch) in &r.lines {
        let cur = repo.p.db.line_by_id(lid)?;
        let cur_state = cur
            .as_ref()
            .filter(|_| repo.p.db.line_by_name(&cur.as_ref().unwrap().name).ok().flatten().is_some())
            .map(|l| repo.line_state(l, &l.head));
        let alive = cur
            .as_ref()
            .map(|l| repo.p.db.line_by_name(&l.name).ok().flatten().map(|x| x.id == l.id).unwrap_or(false))
            .unwrap_or(false);
        let cur_state = if alive { cur_state } else { None };
        if !force && cur_state.as_ref().map(|s| (&s.name, &s.head)) != ch.after().map(|s| (&s.name, &s.head)) {
            return Err(exit(
                1,
                "error: the line changed after this operation; undo the later operations first (layr op log), or use --force",
            ));
        }
        lines.push((lid, ch, cur, alive, cur_state));
    }
    // The heads the checks saw: an in-place undo checks them again under the project lock.
    let seen: Vec<(String, Option<(String, String)>)> = lines
        .iter()
        .map(|(lid, _, _, _, cs)| ((*lid).clone(), cs.as_ref().map(|s| (s.name.clone(), s.head.clone()))))
        .collect();
    // Refusals above publish no "before undo" saves. In the non-in-place case,
    // retain this same project lock through every save and folder replacement.
    let mut working = std::collections::HashMap::new();
    if let Some(lock) = &_lock {
        for (line, save) in prepared {
            let state = match repo.publish_save(ctx, lock, save)? {
                crate::repo::PublishOutcome::Saved(state) => Some(state.id),
                crate::repo::PublishOutcome::Unchanged(id) => repo.working(&line).exists().then_some(id),
                crate::repo::PublishOutcome::Stale => return Ok(None),
            };
            working.insert(line.id, state);
        }
    } else {
        for (_, _, cur, alive, _) in &lines {
            if let Some(line) = cur.as_ref().filter(|_| *alive) {
                let (_, state) = repo.save_working(ctx, line, &leases, "before undo")?;
                working.insert(line.id.clone(), state);
            }
        }
    }
    // The lines with their restored head: their .git folders follow it after the record is made.
    let mut restored: Vec<Line> = Vec::new();
    // In place: the stage of each line is dropped after the record, and each folder that was
    // written is saved (`wb`) to put it back if the record is refused.
    let mut stage_drops: Vec<Line> = Vec::new();
    let mut written: Vec<(Line, Option<String>)> = Vec::new();
    for (lid, ch, cur, alive, cur_state) in lines {
        let mut wb = None;
        match (ch.before(), &cur) {
            (Some(b), Some(l)) if alive => {
                // Save the current content, then restore the old pointers and content.
                wb = working.remove(lid).flatten();
                written.push((l.clone(), wb.clone()));
                // A name change keeps the folder where it is, as `line rename` does.
                if b.name != l.name {
                    repo.p.keep_folder(&l.id, &l.name, &b.name)?;
                }
                let mut l2 = l.clone();
                l2.name = b.name.clone();
                match (&ch.working_before, &ch.working_after) {
                    // Revert only what the operation changed; later work stays.
                    (Some(before), Some(after)) => revert_working(repo, &l2, before, after, force)?,
                    (Some(before), _) => restore_working(repo, &l2, before)?,
                    (None, _) => {}
                }
                if !keep_stage {
                    if in_place {
                        stage_drops.push(l2.clone());
                    } else {
                        repo.drop_stage(&l2)?;
                    }
                }
                let mut back = l2.clone();
                back.head = b.head.clone();
                restored.push(back);
            }
            (Some(b), _) if super::park::is_parked(&b.name) => {
                // A parked line comes back without a folder, as it was.
            }
            (Some(b), _) => {
                // The line was deleted: make it again from its last content.
                let src = ch
                    .working_before
                    .clone()
                    .or(r.data.get("final_state").and_then(|v| v.as_str()).map(|s| s.to_string()))
                    .unwrap_or(b.head.clone());
                let w = repo.p.line_path(&b.name);
                if w.exists() {
                    bail!("{} exists", w.display());
                }
                let l = Line {
                    id: lid.clone(),
                    name: b.name.clone(),
                    head: b.head.clone(),
                    owner: b.owner,
                    machine: repo.p.store.machine.id.clone(),
                };
                repo.materialize(&l, &src, &w)?;
                restored.push(l.clone());
                if let Some(staged) = r.data.get("staged_state").and_then(|v| v.as_str()) {
                    // The index of the deleted line comes back with it.
                    repo.snapshot_state(staged, &repo.p.stage_path(&l.id), false)?;
                    repo.mark_stage(&l)?;
                }
            }
            (None, Some(l)) if alive && !repo.working(l).exists() => {
                // The operation created a line without a folder (a parked line): the record deletes it.
                repo.drop_stage(l)?;
            }
            (None, Some(l)) if alive => {
                // The operation created the line: delete it (content saved first).
                wb = working.remove(lid).flatten();
                repo.p.trash(&repo.working(l))?;
                repo.drop_stage(l)?;
            }
            _ => {}
        }
        rec.lines.insert(
            lid.clone(),
            LineChange {
                transition: crate::model::LineTransition::from_endpoints(cur_state, ch.before().cloned()),
                working_before: wb,
                working_after: ch.working_before.clone(),
            },
        );
    }
    for (name, ol, parent) in &overlay_back {
        let o = repo.overlay_repo(name)?;
        let _l = o.p.lock_maintenance()?;
        crate::overlay::move_overlay_line(&_l, &o, ctx, "undo", ol, parent, Vec::new())?;
    }
    let done = if in_place {
        let states = rec.states.clone();
        let result = (|| -> crate::db::PublishResult<Record> {
            let _commit = leases.lock(&repo.p)?;
            // The heads that the checks saw must still be there: a command that does not take the
            // line lock (line delete, follow, fetch) may have moved one.
            for (lid, before) in &seen {
                let now = repo.p.db.line_by_id(lid)?;
                match (before, now) {
                    (Some((name, from)), Some(now)) if &now.head != from => {
                        return Err(crate::repo::line_moved(name, from, &now.head).into());
                    }
                    (Some((name, _)), None) => return Err(crate::repo::line_gone(name).into()),
                    _ => {}
                }
            }
            repo.commit_record(&_commit, ctx, rec)
        })();
        match result {
            Ok(done) => done,
            Err(e) => {
                if matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
                    crate::repo::discard_unrecorded(repo, &states);
                    for (line, wb) in &written {
                        super::work::put_back(repo, line, wb.as_deref());
                    }
                }
                return Err(e.into());
            }
        }
    } else {
        repo.commit_record(_lock.as_ref().ok_or_else(|| anyhow::anyhow!("missing undo lock"))?, ctx, rec)?
    };
    for line in &stage_drops {
        repo.drop_stage(line)?;
    }
    // The .git folder of each restored line points at its restored head, as after every other move
    // of a head (repo::move_head). A failure only warns: the undo is done.
    for line in &restored {
        if let Err(e) = crate::gitbridge::refresh_git_folder(repo, line) {
            eprintln!("warning: .git folder of line {} not updated: {e:#}", line.name);
        }
    }
    crate::gitbridge::sync_store_access(repo)?;
    outln!(
        ctx,
        "Undid {} {} ({}); undo it with 'layr undo {}'",
        short_op(&r.id),
        operation_name(&r.op),
        fmt_time(r.time),
        short_op(&done.id)
    );
    Ok(Some(0))
}

/// Make the working folder equal to a state (all paths, untracked and ignored included).
pub(crate) fn restore_working(repo: &Repo, line: &Line, state: &str) -> Result<()> {
    // An automatic state of the view of an overlay keeps the whole working content in that overlay's store.
    let (target, full) = repo.working_source(line, state)?;
    let scan = repo.scan(line)?;
    let w = repo.working(line);
    let own = repo.own(line);
    // Automatic states of the project leave the overlay files out: those files stay as they are.
    let private = if full { BTreeSet::new() } else { repo.private_paths(line)? };
    let list: Vec<_> = changes::file_changes(&scan.path, &target)?
        .into_iter()
        .filter(|c| {
            !(skip_path(c.path()) || private.contains(c.path()) || c.old_path().map(|o| private.contains(o)).unwrap_or(false))
        })
        .collect();
    let gone: Vec<&str> = list
        .iter()
        .flat_map(|c| c.old_path().map(String::as_str).into_iter().chain(c.new().is_none().then_some(c.path().as_str())))
        .collect();
    let write: Vec<&str> = list.iter().filter(|c| c.new().is_some()).map(|c| c.path().as_str()).collect();
    fsutil::replace_work_entries(&target, &w, &gone, &write, own)
}

pub fn op(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("log");
    if sub == "export" {
        let h = here(ctx)?;
        h.repo.require(ctx, "records")?;
        ctx.print(&h.repo.p.export_jsonl()?);
        return Ok(0);
    }
    if sub == "import" {
        let h = here(ctx)?;
        h.repo.require(ctx, "records")?;
        let data = super::work::read_caller_file(ctx, args.get(1).map(|s| s.as_str()).unwrap_or("-"), 512 << 20)?;
        let lines: Vec<String> =
            String::from_utf8_lossy(&data).lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_string()).collect();
        let _lock = h.repo.p.lock_maintenance()?;
        let n = _lock.import_lines(&lines, crate::store::Trust::Known)?;
        outln!(ctx, "imported {n} new record(s) of {}", lines.len());
        return Ok(0);
    }
    if sub != "log" && sub != "show" {
        return Err(exit(
            128,
            "usage: layr op log [-n N] [--all] | layr op show <id> | layr op export | layr op import [<file>]",
        ));
    }
    let spec = Spec::new().value("-n").flag("--all").flag("--json");
    let a = parse(&spec, args.get(1..).unwrap_or(&[]))?;
    let h = here(ctx)?;
    let repo = &h.repo;
    if sub == "show" {
        let id = find_record(repo, a.pos.first().ok_or_else(|| exit(128, "usage: layr op show <id>"))?)?;
        let r = repo.p.db.record(&id)?.unwrap();
        outln!(ctx, "{}", serde_json::to_string_pretty(&r)?);
        return Ok(0);
    }
    let n: usize = a.get("-n").map(|v| v.parse()).transpose()?.unwrap_or(30);
    let line = if a.has("--all") { None } else { h.line.as_ref().map(|line| line.id.as_str()) };
    // Preserve the historical behavior: -n 0 prints the first matching record.
    for r in repo.p.db.log_records(line, n.max(1))? {
        if a.has("--json") {
            outln!(ctx, "{}", serde_json::to_string(&r)?);
        } else {
            let undone = if repo.p.db.undone(&r.id)? { " (undone)" } else { "" };
            let what = if matches!(r.op.as_str(), "push" | "sync") {
                format!(
                    " {}: states sent {}, received {}",
                    r.data["remote"].as_str().unwrap_or(""),
                    r.data["states_sent"],
                    r.data["states_received"]
                )
            } else {
                r.states
                    .first()
                    .map(|s| format!(" {} {}", ids::short(&s.id), s.message.lines().next().unwrap_or("")))
                    .unwrap_or_default()
            };
            let session = r.actor.session.as_ref().map(|a| format!(" [{a}]")).unwrap_or_default();
            outln!(
                ctx,
                "{} {} {}{} {}{}{}",
                short_op(&r.id),
                fmt_time(r.time),
                r.actor.name,
                session,
                operation_name(&r.op),
                what,
                undone
            );
        }
    }
    Ok(0)
}

/// Run a command in a temporary writable copy of an exact state and record the result.
pub fn try_cmd(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().paths().flag("--keep").flag("-q|--quiet").value("--check");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    repo.require(ctx, "try")?;
    const USAGE: &str = "usage: layr try [--keep] [-q] <rev> -- <command>...\n\
        \x20      layr try [--keep] [-q] <rev> --check <name>\n\
        Runs the command in a temporary copy of the state <rev> (with a .git folder at its commit) \
        and deletes the copy afterwards; your line does not change. --check runs the command of \
        'layr config check.<name>', as protected refs, merges and the queue run it.";
    let rev = a.pos.first().ok_or_else(|| exit(128, USAGE))?;
    let argv: Vec<String> = match a.get("--check") {
        Some(name) => {
            if !a.paths.is_empty() {
                return Err(exit(128, USAGE));
            }
            let command = repo
                .p
                .config_value(&format!("check.{name}"))?
                .and_then(|v| v.as_str().map(String::from))
                .ok_or_else(|| exit(128, format!("check '{name}' is not defined (layr config check.{name} '<command>')")))?;
            vec!["sh".into(), "-c".into(), command]
        }
        None => {
            if a.paths.is_empty() {
                return Err(exit(128, USAGE));
            }
            a.paths.clone()
        }
    };
    let view = {
        let _lock = repo.p.lock_maintenance()?;
        let current = h.line.as_ref().map(|line| repo.line(&line.id)).transpose()?;
        let view = revs::resolve_view(repo, current.as_ref(), rev).map_err(|e| exit(128, format!("layr try: {e:#}")))?;
        repo.check_view_read(ctx, &view)?;
        if !view.layers.is_empty() {
            repo.save_view(&_lock, ctx, &view)?;
        }
        view
    };
    // `try` is the caller's own command: it gets the caller's environment, except the variables
    // that would point git or layr at the caller's own folder instead of the copy.
    const TO_COPY: &[&str] =
        &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR", "LAYR_LINE"];
    let env: Vec<(String, String)> =
        ctx.env.iter().filter(|(k, _)| !TO_COPY.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    run_check_in(
        ctx,
        repo,
        &view.shared,
        &argv,
        &argv.join(" "),
        &env,
        a.has("-q"),
        a.has("--keep"),
        false,
        (!view.layers.is_empty()).then_some(&view),
    )
}

/// Use the `try` copy and environment. JSON output sends child output to standard error.
pub fn try_state(ctx: &Ctx, repo: &Repo, state: &str, argv: &[String], quiet: bool, json: bool) -> Result<i32> {
    try_state_in(ctx, repo, state, argv, quiet, false, json)
}

fn try_state_in(ctx: &Ctx, repo: &Repo, state: &str, argv: &[String], quiet: bool, keep: bool, json: bool) -> Result<i32> {
    const TO_COPY: &[&str] =
        &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_COMMON_DIR", "LAYR_LINE"];
    let env: Vec<(String, String)> =
        ctx.env.iter().filter(|(k, _)| !TO_COPY.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    run_check_in(ctx, repo, state, argv, &argv.join(" "), &env, quiet, keep, json, None)
}

/// Run a configured check as the caller in a temporary copy of `state` and record its exit code
/// as a check of that state (`command` is the text recorded). The check runs the code of the
/// state, which may come from another user: it gets a clean environment (no tokens or keys of
/// the caller), only HOME, USER, LOGNAME and PATH.
///
/// The copy starts with the warm caches of the state, but its build output is never kept: layr
/// cannot tell whether build output is valid for a state (docs/design.md, section 5).
pub fn run_check(ctx: &Ctx, repo: &Repo, state: &str, argv: &[String], command: &str, quiet: bool) -> Result<i32> {
    run_check_in(ctx, repo, state, argv, command, &[], quiet, false, false, None)
}

#[allow(clippy::too_many_arguments)]
fn run_check_in(
    ctx: &Ctx,
    repo: &Repo,
    state: &str,
    argv: &[String],
    command: &str,
    env: &[(String, String)],
    quiet: bool,
    keep: bool,
    json: bool,
    view: Option<&crate::overlay::View>,
) -> Result<i32> {
    // The check runs outside the store lock on this state: a free step must not remove it meanwhile.
    let _pin = repo.pin(&[state])?;
    let layers = view.map(|v| v.layers.as_slice()).unwrap_or(&[]);
    // The copy starts warm, as an automatic check does (`checks::prepare_copy`).
    with_try_copy(ctx, repo, state, layers, keep, true, |dir| {
        super::checks::prepare_warm_copy(ctx, repo, state, layers, dir);
        if !quiet {
            eprintln!("layr: running '{command}' in {} (state {})", dir.display(), ids::short(state));
        }
        let started = std::time::Instant::now();
        let mut env = env.to_vec();
        env.retain(|(k, _)| k != "LAYR_TRY_VIEW");
        if let Some(view) = view {
            env.push(("LAYR_TRY_VIEW".into(), view.id()?));
        }
        let code = try_command(ctx, repo, state, argv, dir, &env, json)?;
        let _lock = repo.p.lock_maintenance()?;
        let result = serde_json::json!({"command":command,"argv":argv,"exit":code,"seconds":started.elapsed().as_secs_f64()});
        let mut rec = match view {
            Some(view) => super::attest::record_view(repo, view, "check", &serde_json::to_vec(&result)?)?,
            None => super::attest::record(repo, state, "check", &serde_json::to_vec(&result)?)?,
        };
        rec.data["check"] = result;
        repo.commit_record(&_lock, ctx, rec)?;
        if !quiet {
            eprintln!("layr: state {} exit {code}", ids::short(state));
        }
        Ok(code)
    })
}

/// The owners check (docs/ownership.md): the stored table against a replay of the records, and
/// the present states that no owner names (leaks). Pins are local and not compared.
pub struct OwnersCheck {
    pub missing: Vec<crate::db::owners::Row>,
    pub extra: Vec<crate::db::owners::Row>,
    /// Undo owners of deleted lines outside the deleted ring (`owners::stale_undo_rows`).
    pub stale: Vec<crate::db::owners::Row>,
    /// The present states that `gc --repair` frees: no row of the replay or a live pin names them.
    pub freed: Vec<String>,
}

impl OwnersCheck {
    fn clean(&self) -> bool {
        self.missing.is_empty() && self.extra.is_empty() && self.freed.is_empty()
    }
}

fn owners_check(repo: &Repo) -> Result<OwnersCheck> {
    let want = repo.p.recomputed_owners()?;
    let (missing, extra) = repo.p.db.owners_diff(&want)?;
    let stale = repo.p.db.stale_undo_rows()?;
    let freed = repo.p.db.unowned_by(&kept_rows(repo, &want)?)?;
    Ok(OwnersCheck { missing, extra, stale, freed })
}

/// The owner rows that a repair keeps: the replay (keeps included) plus the pins and tree
/// reservations of live processes.
fn kept_rows(repo: &Repo, want: &[crate::db::owners::Row]) -> Result<Vec<crate::db::owners::Row>> {
    let mut rows = want.to_vec();
    let local = repo.p.db.owner_rows()?.into_iter().filter(|r| crate::db::owners::LOCAL_OWNERS.contains(&r.1.as_str()));
    for (state, kind, holder) in local {
        if crate::free::holder_alive(&holder) {
            rows.push((state, kind, holder));
        }
    }
    Ok(rows)
}

/// The bytes that only the storage of these states holds (as `layr du` counts them): clones that
/// other states or lines share are not counted, so the number is what freeing them gives back
/// (blocks shared only among these states are left out, so it is a lower bound).
pub(crate) fn states_bytes(repo: &Repo, states: &[String]) -> u64 {
    states
        .iter()
        .flat_map(|s| [repo.p.state_path(s), repo.p.delta_path(s)])
        .filter(|p| p.exists())
        .filter_map(|p| crate::fs::host().accounting.space(&p).ok().map(|s| s.unique))
        .sum()
}

/// Run a read-only check in one read transaction (a snapshot in WAL mode). It takes no store
/// lock: a lock would empty the trash at its end, which a check must not do.
fn snapshot<T>(repo: &Repo, f: impl FnOnce() -> Result<T>) -> Result<T> {
    repo.p.db.with_read_snapshot(f)
}

/// `layr gc` (check): exit 1 when the table and the records differ, or a state has no owner.
/// The lines name what `layr gc --repair` does.
fn check(ctx: &Ctx, repo: &Repo, quiet: bool) -> Result<i32> {
    let c = snapshot(repo, || owners_check(repo))?;
    if !quiet {
        outln!(ctx, "owners: {} missing, {} extra", c.missing.len(), c.extra.len());
        for (s, k, h) in c.missing.iter().take(5) {
            outln!(ctx, "\tmissing: {} {k} {h}", ids::short(s));
        }
        for (s, k, h) in c.extra.iter().take(5) {
            outln!(ctx, "\textra: {} {k} {h}", ids::short(s));
        }
    }
    if !c.stale.is_empty() {
        let freed: BTreeSet<&String> = c.freed.iter().collect();
        let held: Vec<String> = c.stale.iter().map(|r| r.0.clone()).filter(|s| freed.contains(s)).collect();
        outln!(
            ctx,
            "stale undo: {} owner(s) of deleted lines outside undo.deleted, holding {} that `layr gc --repair` frees",
            c.stale.len(),
            human_size(states_bytes(repo, &held))
        );
    }
    if !c.freed.is_empty() {
        let bytes = states_bytes(repo, &c.freed);
        outln!(ctx, "leaks: {} state(s), {} would be freed by `layr gc --repair`", c.freed.len(), human_size(bytes));
    }
    let removed = removed_overlays_left(repo)?;
    for (name, count, bytes) in &removed {
        outln!(ctx, "removed overlay {name}: {count} state(s), {} would be freed by `layr gc --repair`", human_size(*bytes));
    }
    if c.clean() && removed.is_empty() {
        if !quiet {
            outln!(ctx, "owners ok");
        }
        return Ok(0);
    }
    Ok(1)
}

/// The cache overlays that `overlay remove` removed and whose states are still on this machine: `gc --repair`
/// frees all of them but the empty first state. The check named none of them, so `gc` reported "owners ok"
/// while 2.6 GB of a removed overlay stayed (2026-11-15).
fn removed_overlays_left(repo: &Repo) -> Result<Vec<(String, usize, u64)>> {
    let mut out = Vec::new();
    for (name, root) in repo.removed_overlays()? {
        if !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.exists() {
            continue;
        }
        let orepo = repo.overlay_repo(&name)?;
        let left: Vec<String> = orepo.p.db.present_states()?.into_iter().map(|(id, _)| id).filter(|id| *id != root).collect();
        if !left.is_empty() {
            out.push((name, left.len(), states_bytes(&orepo, &left)));
        }
    }
    Ok(out)
}

/// What eviction (`gc.evict on`) took from this machine: states of the project, cache states of its
/// cache overlays, and the bytes that only their trees held (`states_bytes`, measured before they went).
#[derive(Default)]
struct Evicted {
    states: usize,
    caches: usize,
    bytes: u64,
}

/// Eviction (`gc.evict on`, docs/ownership.md, "States that a store remote holds"): a state that a
/// store remote holds loses its local tree when no strong local owner keeps it. Its record stays;
/// a read fetches the tree back. A state that a cache overlay names, a state with caches, and
/// the bases of layers that stay are kept. The cache states of the cache overlays go by their own
/// rules (`evict_caches`). Off by default: nothing is evicted then.
fn evict_stored(repo: &Repo, stores: &[crate::store_remote::CacheStore]) -> Result<Evicted> {
    let mut out = Evicted::default();
    if !repo.p.gc_evicts() {
        return Ok(out);
    }
    let db = &repo.p.db;
    let named = overlay_named_states(repo)?;
    let rows = db.stored_eviction_candidates()?;
    let copies = crate::store_remote::store_copies(repo)?;
    let mut evict = Vec::new();
    for id in rows {
        let plain = db.state(&id)?.is_some();
        // A copy counts only on the store the remote names now and readable here (`store_copies`),
        // and only a tree that the store format can restore exactly goes (`restorable`).
        if plain && !named.contains(&id) && copies.contains_key(&id) && crate::store_remote::restorable(repo, &id)? {
            evict.push(id);
        }
    }
    let (gone, bytes) = drop_trees_measured(repo, &evict)?;
    out.states = gone;
    out.bytes = bytes;
    #[cfg(target_os = "macos")]
    {
        let (gone, bytes) = evict_bases(repo, &evict)?;
        out.states += gone;
        out.bytes += bytes;
    }
    if !repo.p.is_overlay() {
        let (gone, bytes) = evict_caches(repo, stores)?;
        out.caches = gone;
        out.bytes += bytes;
    }
    Ok(out)
}

/// The most layers that one `gc` gives a complete tree for eviction (`evict_bases`); the rest wait for the next `gc`.
#[cfg(target_os = "macos")]
const EVICTION_KEYFRAMES: usize = 64;

/// A state to evict that is the base of a thin layer that stays keeps its tree (`thin::delete_states`). On APFS nearly
/// every saved state is such a base, so eviction freed almost nothing: 0 of 6 states in a test store, and 1077 states
/// that `cloud` holds stayed in project layr (2026-12-03). Each layer that stays and stands on such a base gets a
/// complete tree (`thin::make_keyframe`, as `gc` does for a long chain), then the bases go. The project lock is held.
#[cfg(target_os = "macos")]
fn evict_bases(repo: &Repo, evict: &[String]) -> Result<(usize, u64)> {
    let kept: BTreeSet<&str> = evict.iter().map(String::as_str).filter(|id| repo.p.has_state(id)).collect();
    if kept.is_empty() {
        return Ok((0, 0));
    }
    let wanted: BTreeSet<&str> = evict.iter().map(String::as_str).collect();
    let base_of = crate::thin::bases(&repo.p)?;
    let upper: Vec<&String> = base_of
        .iter()
        .filter(|(layer, base)| kept.contains(base.as_str()) && !wanted.contains(layer.as_str()))
        .map(|(layer, _)| layer)
        .take(EVICTION_KEYFRAMES)
        .collect();
    if upper.is_empty() {
        return Ok((0, 0));
    }
    for layer in upper {
        crate::thin::make_keyframe(&repo.p, layer)?;
    }
    let again: Vec<String> = kept.into_iter().map(str::to_owned).collect();
    drop_trees_measured(repo, &again)
}

/// `drop_trees`, with the bytes that only the trees that went held: the number of states that lost
/// their trees and those bytes.
fn drop_trees_measured(repo: &Repo, ids: &[String]) -> Result<(usize, u64)> {
    let sizes: BTreeMap<String, u64> = ids.iter().map(|id| (id.clone(), states_bytes(repo, std::slice::from_ref(id)))).collect();
    let gone = drop_trees(repo, ids)?;
    Ok((gone.len(), gone.iter().filter_map(|id| sizes.get(id)).sum()))
}

/// Eviction of cache states (`gc.evict on`, docs/cache-overlays.md, "Eviction"): a cache is the
/// content of an overlay, and a machine keeps only what it uses now. A cache state of a cache overlay
/// loses its local tree when:
/// - a store remote holds it in the key epoch that the store publishes now (read from the store before
///   the lock, `store_remote::cache_stores`), with no key change waiting here
///   (`store_remote::cache_store_copies`);
/// - the records keep it (`cache_kept`: the newest `history` states of each live line, all of them
///   without `history`), so a push or `gc --remote` does not delete it on the remote;
/// - the store format can restore its tree exactly.
///
/// Kept: the empty first state, the newest cache of each line whose working folder is on this machine
/// (the folder is a clone of it, so its blocks are shared and nothing would be freed), a state that a
/// reader pinned, and a state with an `auto`, `park`, `keep` or `deleted` owner (unsaved work, and
/// the final states of deleted lines, which an undelete reads). An `undo` owner does not keep it: the
/// undo ring of an overlay line names its recent caches, so it would keep nearly all of them. A
/// command that takes the cache later (`line new`, merge, a check copy, follow) fetches it back
/// (`store_remote::fetch_caches_on_demand`); when that fails, the folder starts cold. Any other read
/// of the tree (`layr undo`, `overlay show`) restores it from a store remote of the project
/// (`store_remote::restore_state`). A push that changes the key first restores every kept cache that
/// is not here (`store_remote::overlays::push`). Returns the states that went and their bytes.
fn evict_caches(repo: &Repo, stores: &[crate::store_remote::CacheStore]) -> Result<(usize, u64)> {
    let (mut gone, mut bytes) = (0, 0);
    let lines = repo.lines()?;
    for name in repo.overlay_names()? {
        if !repo.cache_data_overlay(&name)? || !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.exists() {
            continue;
        }
        let Some(info) = repo.overlay_info(&name)? else { continue };
        let Ok(orepo) = repo.overlay_repo(&name) else { continue };
        let _lock = orepo.p.lock_maintenance()?;
        let held = crate::store_remote::cache_store_copies(repo, &orepo, &name, stores)?;
        if held.is_empty() {
            continue;
        }
        let Some(kept) = repo.cache_kept(&name)? else { continue };
        let mut live: BTreeSet<String> = BTreeSet::from([info.root.clone()]);
        for line in &lines {
            if repo.p.line_path(&line.name).exists() {
                if let Some(ol) = crate::overlay::find_overlay_line(&orepo.p.db, &info, line)? {
                    live.insert(ol.head);
                }
            }
        }
        let rows = orepo.p.db.cache_eviction_candidates()?;
        let mut evict = Vec::new();
        for id in rows {
            if live.contains(&id) || !held.contains(&id) || !kept.contains(&id) {
                continue;
            }
            let Some(state) = orepo.p.db.state(&id)? else { continue };
            if state.kind == StateKind::Auto || !orepo.p.has_state(&id) || !crate::store_remote::restorable(&orepo, &id)? {
                continue;
            }
            evict.push(id);
        }
        let (n, b) = drop_trees_measured(&orepo, &evict)?;
        gone += n;
        bytes += b;
    }
    Ok((gone, bytes))
}

/// The daily garbage report of a project (`service.rs`): what `layr gc` and `layr fsck --overlays` would find, in
/// one line, or None when both are clean. It only reads. The operations that make data dead free it, so a report
/// names a gap in them (docs/ownership.md).
pub fn garbage_report(repo: &Repo) -> Result<Option<String>> {
    let c = snapshot(repo, || owners_check(repo))?;
    let (cache_items, cache_bytes) = cache_garbage(repo)?;
    if c.clean() && cache_items == 0 {
        return Ok(None);
    }
    Ok(Some(format!(
        "owners {} missing, {} extra; {} leaked state(s), {}; {} cache item(s), {}; `layr gc --repair` frees them",
        c.missing.len(),
        c.extra.len(),
        c.freed.len(),
        human_size(states_bytes(repo, &c.freed)),
        cache_items,
        human_size(cache_bytes)
    )))
}

/// Replace the owners table with the replay of the records (live pins kept) and mark the leaked
/// states dead. Returns the leaks. The caller holds the project lock.
/// `free` frees the leaked states too. Only an explicit `gc --repair` does: a state that a command
/// has recorded but not yet given an owner looks like a leak for a moment (a periodic pass would
/// free it under the command).
/// `diff` is `owners_diff` against the replay when the caller made it with no record added
/// since (the rows that records make are the same); `None` replays here.
pub fn repair_table(
    repo: &Repo,
    free: bool,
    diff: Option<(Vec<crate::db::owners::Row>, Vec<crate::db::owners::Row>)>,
) -> Result<Vec<String>> {
    let (missing, extra) = match diff {
        Some(d) => d,
        None => repo.p.db.owners_diff(&repo.p.recomputed_owners()?)?,
    };
    repo.p.lock_or_borrow()?.write(|tx| tx.apply_owners_diff(&missing, &extra))?;
    for holder in repo.p.db.pin_holders()? {
        if !crate::free::holder_alive(&holder) {
            repo.p.db.release_holder(&holder)?;
        }
    }
    let leaks = repo.p.db.leaked_states()?;
    if free {
        repo.p.lock_or_borrow()?.write(|tx| tx.free_leaks(&leaks))?;
    }
    Ok(leaks)
}

/// `layr gc --repair`: the owners table becomes the replay (plus the live pins), the leaked
/// states are freed, expired refs are released and the side caches are trimmed. The storage of
/// the freed states moves after the lock (`free::finish_project`), then the trash is emptied.
/// With `dry`, nothing changes: it prints what it would free.
fn repair_project(
    ctx: &Ctx,
    repo: &Repo,
    dry: bool,
    quiet: bool,
    free: bool,
    bases_read: Option<&BTreeMap<String, String>>,
) -> Result<usize> {
    #[cfg(not(target_os = "macos"))]
    let _ = bases_read;
    if dry {
        repair_temporary(ctx, repo, true, quiet)?;
        let c = snapshot(repo, || owners_check(repo))?;
        let queued: Vec<String> = repo.p.db.queued_frees()?;
        let bytes = states_bytes(repo, &c.freed);
        if !quiet {
            outln!(ctx, "would delete {} state(s), {}", c.freed.len() + queued.len(), human_size(bytes));
            for id in c.freed.iter().take(50) {
                outln!(ctx, "\t{}", ids::short(id));
            }
            let caches = excess_caches(&repo.p)?;
            outln!(ctx, "would delete {} cache(s)", caches.len());
            for (_, name) in caches.iter().take(50) {
                outln!(ctx, "\t{name}");
            }
        }
        return Ok(c.freed.len());
    }
    // Plan outside the project lock. A changed record invalidates the entire plan: retry
    // without the lock rather than replaying records while other commands wait.
    let mut attempts = 0;
    let evicted: Evicted;
    // The key epochs that the store remotes publish now, read before the lock (network).
    let stores =
        if repo.p.gc_evicts() && !repo.p.is_overlay() { crate::store_remote::cache_stores(ctx, repo) } else { Vec::new() };
    let leaks = loop {
        attempts += 1;
        let (mark, diff) = {
            let _t = crate::trace::begin("repair: plan");
            snapshot(repo, || {
                let want = repo.p.recomputed_owners()?;
                Ok((repo.p.db.records_mark()?, repo.p.db.owners_diff(&want)?))
            })?
        };
        let overlays = repo.overlay_plan();
        // Test hook (tests/t127-repair-plan.sh): after plan N, write `planned.N` in the folder and
        // wait for `go.N`, so a test changes the project between the plan and the lock.
        if let Some(dir) = std::env::var_os("LAYR_TEST_REPAIR_WAIT").map(std::path::PathBuf::from) {
            std::fs::write(dir.join(format!("planned.{attempts}")), b"")?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !dir.join(format!("go.{attempts}")).exists() {
                anyhow::ensure!(std::time::Instant::now() < deadline, "test hook: no go.{attempts}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        let _lock = repo.p.lock_maintenance()?;
        if repo.p.db.records_mark()? != mark {
            if attempts < 3 {
                continue;
            }
            anyhow::bail!("project changed during the command; run it again");
        }
        let leaks = repair_table(repo, free, Some(diff))?;
        evicted = evict_stored(repo, &stores)?;
        for expired in repo.p.db.expired_refs(ids::now_ms())? {
            let mut rec = crate::model::DraftRecord::new("ref.expire");
            rec.data = serde_json::json!({"ref_change": crate::model::RefChange { name:expired.name.clone(),before:Some(expired),after:None }});
            repo.commit_record(&_lock, ctx, rec)?;
        }
        // Old cache snapshots of states (build output; the states stay).
        let caches = trash_excess_caches(&repo.p)?;
        if !caches.is_empty() {
            let mut rec = crate::model::DraftRecord::new("gc");
            rec.data = serde_json::json!({"deleted": [], "caches": caches});
            repo.commit_record(&_lock, ctx, rec)?;
        }
        // Cache overlay lines of deleted lines (their states go below), and overlays with a
        // history limit (docs/cache-overlays.md).
        if let Err(e) = repo.free_removed_overlays(ctx) {
            eprintln!("warning: removed cache overlays stay until the next gc: {e:#}");
        }
        match overlays {
            Ok(plan) => repo.commit_overlay_plan(ctx, plan),
            Err(e) => eprintln!("warning: overlays: old states stay until the next gc: {e:#}"),
        }
        // The working content of automatic states that are gone, kept in the stores of overlays.
        if let Err(e) = repo.drop_dead_auto_states(ctx) {
            eprintln!("warning: overlays: the working content of dropped automatic states stays until the next gc: {e:#}");
        }
        #[cfg(target_os = "macos")]
        {
            let lines = repo.lines()?;
            let heads: BTreeSet<String> = lines.iter().map(|l| l.head.clone()).collect();
            let mut done = crate::thin::upkeep_with(&repo.p, &heads, bases_read)?;
            // Final states of deleted lines that are still thin: their background keyframe
            // (`free::keyframe_later`) did not run.
            let finals = repo.p.db.deleted_owned_states()?;
            for id in finals.iter().filter(|id| repo.p.delta_path(id).is_dir()) {
                crate::thin::make_keyframe(&repo.p, id)?;
                done.keyframes += 1;
            }
            // Saved statuses of lines that are gone.
            let ids: BTreeSet<String> = lines.iter().map(|l| format!("{}.cache", l.id)).collect();
            if let Ok(rd) = std::fs::read_dir(repo.p.meta_dir().join("status")) {
                for e in rd.flatten() {
                    if !ids.contains(&e.file_name().to_string_lossy().into_owned()) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
            if done.views + done.keyframes + done.deleted > 0 {
                eprintln!(
                    "thin states: {} view(s) removed, {} complete tree(s) made, {} kept base(s) deleted",
                    done.views, done.keyframes, done.deleted
                );
            }
        }
        repo.prune_all_bases()?;
        if crate::gitbridge::has_store(repo) {
            crate::gitbridge::prune_indexes(repo)?;
        }
        // Saved overlap compares of states that are gone (radar.rs).
        let _ = repo.prune_compares();
        break leaks;
    };
    // The storage of the freed states: the leaks above and states that died before this repair.
    let freed = crate::free::finish_project(&repo.p)?;
    repair_temporary(ctx, repo, false, quiet)?;
    crate::store::empty_trash(&repo.p.trash_dir()?, None)?;
    // OCI blobs that no export names (a failed export), and saved scans of removed or changed
    // trees. Every gc path runs them: the daemon, overlay projects and the command.
    if repo.p.meta_dir().join("oci").is_dir() {
        let age = std::time::Duration::from_secs(3600);
        if let Err(e) = crate::oci::Cache::for_repo(repo).and_then(|c| crate::oci::prune_blobs(&c, age)) {
            eprintln!("warning: unnamed OCI blobs stay until the next gc: {e:#}");
        }
    }
    if let Some(prune) = crate::fs::host().prune_observations {
        prune(&repo.p.dir)?;
    }
    if !quiet {
        outln!(ctx, "freed {freed} state(s), {} leaked", leaks.len());
        if evicted.states + evicted.caches > 0 {
            outln!(
                ctx,
                "evicted {} state(s) and {} cache state(s) that a store remote holds, at least {} freed",
                evicted.states,
                evicted.caches,
                human_size(evicted.bytes)
            );
        }
    }
    Ok(freed)
}

/// Reclaim temporary copies of this project and its local, visible overlays. A copied tree
/// inherits source times, so neither old mtime nor a missing owner proves that a copy is dead.
/// Older names without a creator stay for explicit inspection. New APFS copies name their pid.
fn repair_temporary(ctx: &Ctx, repo: &Repo, dry: bool, quiet: bool) -> Result<()> {
    repair_project_temporary(ctx, &repo.p, dry, quiet)?;
    if !repo.p.is_overlay() {
        for name in repo.visible_overlay_names(ctx)? {
            if !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.exists() {
                continue;
            }
            let overlay = repo.overlay_repo(&name)?;
            repair_project_temporary(ctx, &overlay.p, dry, quiet)?;
        }
    }
    Ok(())
}

fn repair_project_temporary(ctx: &Ctx, project: &Project, dry: bool, quiet: bool) -> Result<()> {
    for dir in [project.scan_dir(), project.work_dir()] {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("read temporary folder {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            match crate::store::creator_gone(&name.to_string_lossy()) {
                Some(true) => {
                    if !dry {
                        project.trash(&path).with_context(|| format!("remove abandoned temporary copy {}", path.display()))?;
                    }
                    if !quiet {
                        let verb = if dry { "would remove" } else { "removed" };
                        outln!(ctx, "{verb} temporary copy: {}", path.display());
                    }
                }
                None if !quiet => outln!(ctx, "kept temporary copy (creator unknown): {}", path.display()),
                _ => {}
            }
        }
    }
    Ok(())
}

/// `layr fsck --overlays`: the cache data of this project that nothing keeps, by reason, with its bytes
/// (apparent sizes). The operations that make cache data dead delete it, so after them the report is
/// 0 (docs/cache-overlays.md). It only reads. Exit code 1 when it finds any.
fn fsck_caches(ctx: &Ctx) -> Result<i32> {
    let h = here(ctx)?;
    let repo = &h.repo;
    repo.require(ctx, "fsck")?;
    let (states, bytes) = cache_garbage_with(repo, &mut |line| outln!(ctx, "{line}"))?;
    outln!(ctx, "unreachable cache data: {states} item(s), {bytes} bytes");
    Ok(if states == 0 { 0 } else { 1 })
}

/// The cache data of this project that nothing keeps: items and bytes (`fsck --overlays`).
fn cache_garbage(repo: &Repo) -> Result<(usize, u64)> {
    cache_garbage_with(repo, &mut |_| {})
}

/// `cache_garbage`, with a line for each kind to `say`.
fn cache_garbage_with(repo: &Repo, say: &mut dyn FnMut(String)) -> Result<(usize, u64)> {
    let _lock = repo.p.lock_maintenance()?;
    let (mut states, mut bytes) = (0usize, 0u64);
    for name in repo.overlay_names()? {
        if !repo.limited_history(&name)? {
            continue;
        }
        if !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.exists() {
            continue;
        }
        let orepo = repo.overlay_repo(&name)?;
        let orphans = repo.orphan_cache_lines(&orepo)?;
        let dead = repo.cache_unreachable(&name)?;
        let size: u64 = dead.iter().map(|id| crate::overlay::tree_size(&orepo.p.state_path(id))).sum();
        say(format!(
            "overlay {name}: {} unreachable state(s), {} bytes; {} overlay line(s) of deleted lines",
            dead.len(),
            size,
            orphans.len()
        ));
        states += dead.len() + orphans.len();
        bytes += size;
    }
    let old = excess_caches(&repo.p)?;
    let size: u64 = old.iter().map(|(id, name)| crate::overlay::tree_size(&repo.p.cache_path(id, name))).sum();
    say(format!("old cache snapshots of states: {}, {} bytes", old.len(), size));
    states += old.len();
    bytes += size;
    Ok((states, bytes))
}

/// The cache snapshots of states (`<state>@<path>` in `states/`), from layr before cache overlays:
/// no line takes them, so they all go (docs/cache-overlays.md, section 8). The states stay.
/// Returns `(state, snapshot name)`.
pub fn excess_caches(p: &Project) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(p.states_dir()).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some((id, _)) = name.split_once('@') {
            if crate::model::is_cache_name(&name, id) {
                out.push((id.to_string(), name.clone()));
            }
        }
    }
    Ok(out)
}

/// Move the old cache snapshots of states into the trash. Returns their names.
pub fn trash_excess_caches(p: &Project) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for (id, name) in excess_caches(p)? {
        p.trash(&p.cache_path(&id, &name))?;
        out.push(name);
    }
    Ok(out)
}

/// `layr gc --all-projects`: the retention of every project of the store, for a run by hand. A
/// project that fails does not stop the others; the exit code is 1 then.
fn gc_all_projects(ctx: &Ctx, dry: bool, quiet: bool) -> Result<i32> {
    let mut code = 0;
    // A project on a volume that cannot be used is skipped: nothing is deleted for it.
    for (project, volume, reason) in ctx.store.layout()?.missing() {
        if !project.contains('%') {
            eprintln!("layr gc: skipped project {project} (volume '{volume}' is not usable): {reason}");
        }
    }
    for name in ctx.store.project_names()?.into_iter().filter(|n| !n.contains('%')) {
        let result = Repo::open(ctx, &name).and_then(|repo| {
            repo.require(ctx, "gc")?;
            let freed = repair_project(ctx, &repo, dry, true, false, None)?;
            if !dry {
                // Retirement only frees space; the free step of a later command retries it.
                if let Err(e) = crate::objstore::retire_native(&repo) {
                    eprintln!("warning: native copies of {name} not retired: {e:#}");
                }
            }
            super::objects::maintain_for_gc(ctx, &repo, dry, quiet)?;
            Ok(freed)
        });
        match result {
            Ok(freed) if !quiet => outln!(ctx, "{name}: {freed} state(s)"),
            Ok(_) => {}
            Err(e) => {
                eprintln!("layr gc ({name}): {e:#}");
                code = 1;
            }
        }
    }
    Ok(code)
}

pub fn gc(ctx: &Ctx, args: &[String]) -> Result<i32> {
    crate::store::EMPTY_TRASH_FULLY.store(true, std::sync::atomic::Ordering::SeqCst);
    if args.iter().any(|v| v == "--remote" || v.starts_with("--remote=")) {
        return crate::cmd::store_maintenance::command(ctx, "gc", args);
    }
    let spec = Spec::new().flag("-n|--dry-run").flag("-q|--quiet").flag("--repair").flag("--dedup").flag("--all-projects");
    let a = parse(&spec, args)?;
    if a.has("--all-projects") {
        let code = gc_all_projects(ctx, a.has("-n"), a.has("-q"))?;
        print_trash_errors(&ctx.store);
        return Ok(code);
    }
    let h = here(ctx)?;
    h.repo.require(ctx, "gc")?;
    // Copies that fast lines no longer need (docs/layrfs-lab.md).
    #[cfg(target_os = "linux")]
    if !a.has("-n") {
        // Test hooks: shorter ages than a day and ten minutes.
        let hours = ctx.env("LAYR_FAST_SEED_HOURS").and_then(|v| v.parse::<u64>().ok()).unwrap_or(24);
        let minutes = ctx.env("LAYR_FAST_RO_MINUTES").and_then(|v| v.parse::<u64>().ok()).unwrap_or(10);
        match crate::views::sweep_fast(
            &h.repo,
            std::time::Duration::from_secs(hours * 3600),
            std::time::Duration::from_secs(minutes * 60),
        ) {
            Ok(n) if n > 0 && !a.has("-q") => outln!(ctx, "removed {n} unused fast line copies"),
            Ok(_) => {}
            Err(e) => eprintln!("warning: fast line copies: {e:#}"),
        }
    }
    // The layers on disk, read once: the bases check, the repair and the thin-state upkeep share them.
    let (disk_bases, bases_diff) = h.repo.p.layer_bases_check()?;
    // Test hook (tests/t120-bases-check.sh): wait after the read of the layers, so a test can make
    // a layer before the repair of the table.
    if let Some(ms) = std::env::var("LAYR_TEST_GC_PAUSE_MS").ok().and_then(|v| v.parse::<u64>().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    let code = if a.has("--repair") {
        repair_project(ctx, &h.repo, a.has("-n"), a.has("-q"), true, Some(&disk_bases))?;
        // Trees of imported states that no strong owner keeps: git builds them again on read.
        let built = repair_built(&h.repo, a.has("-n"))?;
        if !a.has("-q") {
            let verb = if a.has("-n") { "would free" } else { "freed" };
            outln!(ctx, "{verb} {} built Git state(s) (rebuilt on read)", built.len());
            for id in built.iter().take(50) {
                outln!(ctx, "\t{}", ids::short(id));
            }
        }
        0
    } else {
        check(ctx, &h.repo, a.has("-q"))?
    };
    // The table of thin-layer bases must match the layers on disk (`gc --repair` repairs it). The
    // disk was read before the lock: a command may have made or removed a layer since. Only the
    // rows that differ from that read change, and only while the disk still agrees with it: the row
    // of a layer made since stays, a row is removed only while its layer is still not on disk.
    if a.has("--repair") && !a.has("-n") && !bases_diff.is_empty() {
        let _lock = h.repo.p.lock_or_borrow()?;
        let rows = h.repo.p.db.bases_rows()?;
        let set: BTreeMap<String, String> = disk_bases
            .iter()
            .filter(|(state, base)| rows.get(*state) != Some(*base) && h.repo.p.delta_path(state).is_dir())
            .map(|(s, b)| (s.clone(), b.clone()))
            .collect();
        let gone: Vec<String> = rows
            .keys()
            .filter(|state| !disk_bases.contains_key(*state) && !h.repo.p.delta_path(state).is_dir())
            .cloned()
            .collect();
        h.repo.p.lock_or_borrow()?.write(|tx| tx.fix_bases(&set, &gone))?;
    }
    if !a.has("-q") || !bases_diff.is_empty() {
        let verb = if a.has("--repair") && !a.has("-n") { "repaired" } else { "differ" };
        outln!(ctx, "layer bases: {} difference(s), {verb}", bases_diff.len());
        for line in bases_diff.iter().take(20) {
            outln!(ctx, "\t{line}");
        }
    }
    leftovers(ctx, &h.repo, a.has("--repair"), a.has("-n"), a.has("-q"))?;
    stale_stages(ctx, &h.repo, a.has("-n"), a.has("-q"))?;
    if !a.has("-n") {
        // Retirement only frees space: an overlay that cannot open must not stop the object maintenance below.
        if let Err(e) = crate::objstore::retire_native(&h.repo) {
            eprintln!("warning: native copies not retired: {e:#}");
        }
        // The files of the git history live once, in the object store (docs/git-on-objects.md).
        match crate::gitpack::maintain(ctx, &h.repo) {
            Ok(Some(line)) if !a.has("-q") => outln!(ctx, "{line}"),
            Ok(_) => {}
            Err(e) => eprintln!("warning: the git store keeps its blobs: {e:#}"),
        }
    }
    super::objects::maintain_for_gc(ctx, &h.repo, a.has("-n"), a.has("-q"))?;
    // The byte limit of the cache storage here (docs/cache-overlays.md, "Byte limit of cache storage").
    match crate::cache_limit::enforce(&h.repo, a.has("-n"), true) {
        Ok(Some(report)) if report.notable() => {
            let msg = crate::cache_limit::summary(&report, a.has("-n"));
            if !a.has("-q") {
                outln!(ctx, "{msg}");
            } else if report.over_after() {
                eprintln!("{msg}");
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("warning: the cache storage stays over its limit: {e:#}"),
    }
    // After the project lock is released: hashing and comparing cache files takes long.
    let shared = if a.has("--dedup") { Some(crate::dedup::run(&h.repo, a.has("-n"))?) } else { None };
    if let Some(r) = &shared {
        if !a.has("-q") {
            let what = match r.bytes {
                crate::dedup::Bytes::Candidates(n) => format!("would remap up to {}", human_size(n)),
                crate::dedup::Bytes::Remapped(n) => format!("remapped {}", human_size(n)),
            };
            outln!(ctx, "{what} in {} cache file(s), {:.1} s", r.files, r.seconds);
        }
        if r.end == crate::dedup::End::Unsupported {
            eprintln!("warning: gc --dedup: the file system cannot share ranges (FIDEDUPERANGE unsupported)");
        }
        if let Some(first) = &r.first_failure {
            eprintln!("warning: gc --dedup: {} dedup error(s); first: {first}", r.failed);
        }
    }
    print_trash_errors(&ctx.store);
    // An explicit --dedup whose remap failed is no success.
    Ok(if shared.is_some_and(|r| r.failed > 0) { code.max(1) } else { code })
}

/// The staging folders that a stopped command left (`stages::stale`), with the partial tree in each: a build of a
/// cache state that a full disk or a signal stopped. `gc` removes them; `gc -n` lists them.
fn stale_stages(ctx: &Ctx, repo: &Repo, dry: bool, quiet: bool) -> Result<()> {
    let found = repo.stale_stages()?;
    if found.is_empty() {
        return Ok(());
    }
    for path in &found {
        if !dry {
            repo.p.trash_background(path)?;
        }
    }
    if !quiet {
        let verb = if dry { "would remove" } else { "removed" };
        outln!(ctx, "{verb} {} staging folder(s) of stopped commands", found.len());
        for path in found.iter().take(20) {
            outln!(ctx, "\t{}", path.display());
        }
    }
    Ok(())
}

/// The folders that a cache swap left (`<cache>.layr-old-<id>`, `<cache>.layr-new-<id>`): `gc`
/// reports them with their size; `gc --repair` moves them to the trash, unless a process uses them
/// or the swap is not finished (the next save finishes it).
fn leftovers(ctx: &Ctx, repo: &Repo, repair: bool, dry: bool, quiet: bool) -> Result<()> {
    for l in repo.cache_leftovers()? {
        let size = human_size(l.bytes);
        let state = match &l.kept {
            Some(why) => format!("kept ({why})"),
            None if repair && dry => "would remove".to_string(),
            None if repair => {
                repo.p.trash(&l.path)?;
                "removed".to_string()
            }
            None => "leftover (layr gc --repair removes it)".to_string(),
        };
        if !quiet {
            outln!(ctx, "{state}: {}: {} ({size})", l.line, l.rel);
        }
    }
    Ok(())
}

/// Owner kinds that keep the tree of a state (docs/ownership.md, "Storage that a live state
/// needs"). `parent`, `derived`, `ref`, `tag`, `remote-ref` and `export` keep only the record.
/// `conflict` is kept too: a conflict needs the trees of its base, ours and theirs.
use crate::db::owners::TREE_OWNERS;

/// `gc --repair`: frees the trees of imported states that no owner keeps, and that git can build
/// again (`gitbridge::build_tree`). A dry run lists them and frees nothing.
fn repair_built(repo: &Repo, dry: bool) -> Result<Vec<String>> {
    let _lock = (!dry).then(|| repo.p.lock_maintenance()).transpose()?;
    let freed = drop_built_imports(repo, dry)?;
    if !dry && !freed.is_empty() {
        repo.prune_all_bases()?;
    }
    Ok(freed)
}

/// Rounds of freeing: a round frees the states that no owner keeps and no present layer uses as
/// its base. A base is freed in a later round, after its layers went. A tree that git built lately
/// stays, as in the free step (`gitbridge::keep_newest_built`).
pub(crate) fn drop_built_imports(repo: &Repo, dry: bool) -> Result<Vec<String>> {
    let mut freed = Vec::new();
    loop {
        let kept: BTreeSet<String> = repo
            .p
            .db
            .owner_rows()?
            .into_iter()
            .filter(|(_, kind, _)| TREE_OWNERS.contains(&kind.as_str()))
            .map(|(state, _, _)| state)
            .collect();
        let bases: BTreeSet<String> = repo.p.db.present_layer_bases()?.into_iter().collect();
        let candidates: Vec<String> = repo
            .p
            .db
            .present_states()?
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !kept.contains(id) && !bases.contains(id) && !crate::gitbridge::recently_built(&repo.p, id))
            .collect();
        let round: Vec<String> = crate::gitbridge::buildable_set(repo, &candidates)?.into_iter().collect();
        if round.is_empty() {
            break;
        }
        if dry {
            freed.extend(round);
            break;
        }
        let gone = drop_trees(repo, &round)?;
        if gone.is_empty() {
            break;
        }
        freed.extend(gone);
    }
    Ok(freed)
}

/// Print the trash entries that the last emptying could not delete (`<store>/trash.errors`).
fn print_trash_errors(store: &crate::store::Store) {
    // Each volume keeps its own report beside its trash.
    let mut roots = vec![store.root.clone()];
    roots.extend(store.layout().map(|l| l.ready_volume_paths()).unwrap_or_default());
    for root in roots {
        let path = root.join("trash.errors");
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        eprintln!("warning: {} trash entries could not be deleted ({}):", text.lines().count(), path.display());
        for line in text.lines() {
            eprintln!("\t{line}");
        }
    }
}

pub fn fsck(ctx: &Ctx, args: &[String]) -> Result<i32> {
    if args.iter().any(|v| v == "--remote" || v.starts_with("--remote=")) {
        return crate::cmd::store_maintenance::command(ctx, "fsck", args);
    }
    let args = &super::overlay_args("fsck", args, &[("--caches", "--overlays")])?;
    if args.iter().any(|v| v == "--caches") {
        return fsck_caches(ctx);
    }
    let spec = Spec::new().flag("--repair");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    repo.require(ctx, "fsck")?;
    let _lock = repo.p.lock_maintenance()?;
    let mut problems = 0;
    let ic: String = repo.p.db.integrity_check()?;
    if ic != "ok" {
        problems += 1;
        outln!(ctx, "database: {ic}");
    }
    match repo.p.verify_records() {
        Ok(v) => {
            for (m, n) in v {
                outln!(ctx, "records of machine {}: {n}, signatures ok", &ids::display(&m)[..8]);
            }
        }
        Err(err) => {
            problems += 1;
            outln!(ctx, "records: {err:#}");
        }
    }
    // Owners (docs/ownership.md): the table must equal the replay of the records, and every
    // present state needs an owner. The same check as `layr gc`.
    let c = owners_check(repo)?;
    if !c.clean() {
        problems += 1;
        outln!(
            ctx,
            "owners differ from the records: {} missing, {} extra, {} leaked",
            c.missing.len(),
            c.extra.len(),
            c.freed.len()
        );
        for (s, k, h) in c.missing.iter().take(5) {
            outln!(ctx, "\tmissing: {} {k} {h}", ids::short(s));
        }
        for (s, k, h) in c.extra.iter().take(5) {
            outln!(ctx, "\textra: {} {k} {h}", ids::short(s));
        }
        if a.has("--repair") {
            repair_table(repo, true, None)?;
            outln!(ctx, "owners rewritten from the records; leaked states marked for freeing");
        }
    }
    // Snapshots without a record: a save that stopped between its snapshot and its record.
    for e in std::fs::read_dir(repo.p.states_dir())?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let id = name.split('@').next().unwrap_or(&name).to_string();
        match repo.p.db.state(&id)? {
            None if crate::free::preparing_state(&repo.p, &id)? => continue,
            None => {
                problems += 1;
                if a.has("--repair") {
                    crate::fs::remove(&e.path())?;
                    outln!(ctx, "deleted snapshot without record: {name}");
                } else {
                    outln!(ctx, "snapshot without record (leftover of an interrupted save): {name} (use --repair)");
                }
            }
            Some(_) => {}
        }
    }
    problems += fsck_objects(ctx, &repo.p, "", a.has("--repair"))?;
    let ids_v = repo.p.db.present_states()?.into_iter().map(|(id, _)| id);
    for id in ids_v {
        if !repo.p.has_state(&id) {
            problems += 1;
            let deleted = repo.p.db.state(&id)?.and_then(|s| s.line).is_some_and(|l| repo.p.db.line_deleted(&l).unwrap_or(false));
            let note = if deleted { " (of a deleted line)" } else { "" };
            outln!(ctx, "state {} is marked present but missing{note}", ids::short(&id));
            if a.has("--repair") {
                repo.p.lock_or_borrow()?.write(|tx| tx.set_present(&id, false))?;
            }
        }
    }
    for l in repo.lines()? {
        if l.machine == repo.p.store.machine.id && !repo.working(&l).exists() && !super::park::is_parked(&l.name) {
            problems += 1;
            outln!(ctx, "line {} has no working folder (layr adopt {})", l.name, l.name);
        }
    }
    if !repo.p.is_overlay() {
        problems += fsck_overlays(ctx, repo, a.has("--repair"))?;
    }
    outln!(ctx, "{problems} problem(s)");
    Ok(if problems > 0 { 1 } else { 0 })
}

/// The damage of the object store of `p` (#452, #453). A repair that has something to do needs the
/// store to itself: it moves a damaged object or dictionary to `damaged/` (the next write of that object writes it again) and
/// writes a damaged state record again from the signed record of its state, or moves it aside when
/// the signed record names no objects. An object that a state reaches and that is missing stays
/// reported until a full write of the same content makes it again.
fn fsck_objects(ctx: &Ctx, p: &crate::store::Project, label: &str, repair: bool) -> Result<usize> {
    use layr_objects::store::Damaged;
    if !crate::objstore::exists(p) {
        return Ok(0);
    }
    let mut store = crate::objstore::open_existing(p)?;
    let mut damage = store.damage()?;
    // Only moving or writing files needs the store to itself; the check runs beside readers.
    if repair && damage.iter().any(|d| !matches!(d.item, Damaged::Missing(_))) {
        drop(store);
        store = layr_objects::Store::try_open_for_prune(&crate::objstore::dir(p), layr_objects::Keying::Plain)?
            .ok_or_else(|| anyhow::anyhow!("object store is in use; retry fsck --repair after its readers/imports finish"))?;
        damage = store.damage()?;
    }
    for d in &damage {
        let outcome = match (&d.item, repair) {
            (Damaged::Missing(_), _) => {
                " (write it again: save in the line and run layr objects import head --full, or delete the line with layr line delete -D --discard)".to_string()
            }
            (_, false) => " (use --repair)".to_string(),
            (Damaged::Record(state), true) => match crate::objstore::recorded_refs(p, state)? {
                Some(refs) => {
                    store.set_state(state, &refs)?;
                    ": written again from the signed record".to_string()
                }
                None => format!(": moved to {}", store.quarantine(&d.item)?.display()),
            },
            (Damaged::Object(_) | Damaged::Dictionary(_), true) => format!(": moved to {}", store.quarantine(&d.item)?.display()),
        };
        outln!(ctx, "{label}{}{outcome}", d.reason);
    }
    Ok(damage.len())
}

/// The overlays of a project (their records, states and snapshots) and the lines that show them
/// (each layer exists; a kept base equals its layers).
fn fsck_overlays(ctx: &Ctx, repo: &Repo, repair: bool) -> Result<usize> {
    let mut problems = 0;
    for name in repo.visible_overlay_names(ctx)? {
        // A machine that is not a reader of an overlay never receives its project.
        if !repo.p.store.project_dir(&format!("{}%{name}", repo.p.name))?.exists() {
            outln!(ctx, "overlay {name}: not on this machine (no key)");
            continue;
        }
        let o = match repo.overlay_repo(&name) {
            Ok(o) => o,
            Err(e) => {
                problems += 1;
                outln!(ctx, "overlay {name}: {e:#}");
                continue;
            }
        };
        match o.p.verify_records() {
            Ok(v) => {
                let n: u64 = v.iter().map(|x| x.1).sum();
                outln!(ctx, "overlay {name}: {n} records, signatures ok");
            }
            Err(err) => {
                problems += 1;
                outln!(ctx, "overlay {name}: records: {err:#}");
            }
        }
        problems += fsck_objects(ctx, &o.p, &format!("overlay {name}: "), repair)?;
        for e in std::fs::read_dir(o.p.states_dir())?.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            if o.p.db.state(&id)?.is_none() && !crate::free::preparing_state(&o.p, &id)? {
                problems += 1;
                if repair {
                    crate::fs::remove(&e.path())?;
                    outln!(ctx, "overlay {name}: deleted snapshot without record: {id}");
                } else {
                    outln!(ctx, "overlay {name}: snapshot without record: {id} (use --repair)");
                }
            }
        }
        for l in o.lines()? {
            if !o.p.has_state(&l.head) && crate::objstore::verified(&o.p, &l.head)?.is_none() {
                // Remote sync imports cache records for every platform, but only the local
                // platform's trees. An intentional absence is not damage; a present/deleted
                // marker or a local-platform head still requires the normal error below.
                let foreign_cache =
                    o.p.db
                        .state(&l.head)?
                        .is_some_and(|state| crate::cache_overlay::other_platform(state.cache_platform.as_deref()));
                if foreign_cache && o.p.db.state_flags(&l.head)? == Some((false, false)) {
                    outln!(ctx, "overlay {name}: the head of line {} is not local (another cache platform)", l.name);
                    continue;
                }
                // A plain fetch or clone takes only the records of a cache overlay (docs/remotes.md): a cache that it
                // left on a store remote is not damage, a command that needs it fetches it on demand. A cache of this
                // machine that no push gave to a store remote is damage.
                let left_cache = o.p.db.state(&l.head)?.is_some_and(|state| state.cache_of.is_some())
                    && o.p.db.state_flags(&l.head)? == Some((false, false))
                    && repo.cache_data_overlay(&name)?
                    && crate::store_remote::cache_on_store_remote(repo, &o, &l.head)?;
                if left_cache {
                    outln!(ctx, "overlay {name}: the head of line {} is on the store remote (fetched on demand)", l.name);
                    continue;
                }
                problems += 1;
                let deleted = crate::overlay::orphan_overlay_line(&l, &repo.p.db)?;
                let note = if deleted { " (of a deleted line)" } else { "" };
                outln!(ctx, "overlay {name}: the head of line {}{note} is missing", l.name);
            }
        }
    }
    // Cache overlay lines of deleted lines go (also when their heads exist), as at gc.
    if repair {
        for (name, line) in repo.drop_orphan_cache_lines(ctx)? {
            outln!(ctx, "overlay {name}: deleted line {line} (of a deleted line)");
        }
    }
    for l in repo.lines()? {
        let layers = repo.layers(&l)?;
        if layers.iter().any(|layer| {
            repo.need_overlay(&layer.overlay).is_ok_and(|info| info.hidden)
                && !repo.reads_overlay(&layer.overlay, ctx.caller.uid, ctx.caller.gid).unwrap_or(false)
        }) {
            continue;
        }
        if layers.is_empty() || l.machine != repo.p.store.machine.id {
            continue;
        }
        let mut ok = true;
        for x in &layers {
            if repo.overlay_repo(&x.overlay).map(|o| o.p.has_state(&x.state)).unwrap_or(false) {
                continue;
            }
            ok = false;
            problems += 1;
            outln!(ctx, "line {} shows state {} of overlay {}, which is missing", l.name, ids::short(&x.state), x.overlay);
        }
        if !ok {
            continue;
        }
        // The kept base against a new assembly of the same layers (a new line's base has empty
        // cache folders where the state may have files).
        let base = repo.head_tree(&l)?;
        let fresh = repo.assemble(&l, &l.head, &layers)?;
        let caches = repo.cache_paths(&repo.working(&l))?;
        let in_cache = |p: &str| caches.iter().any(|c| p == c || p.starts_with(&format!("{c}/")));
        let diff: Vec<String> = changes::file_changes(&base, &fresh.path)?
            .into_iter()
            .filter(|c| !skip_path(c.path()) && !in_cache(c.path()))
            .map(|c| c.path().clone())
            .collect();
        if !diff.is_empty() {
            problems += 1;
            outln!(ctx, "line {}: its base differs from its layers in {} path(s)", l.name, diff.len());
            if repair {
                repo.prune_bases(&l, None, 0)?;
            }
        }
    }
    Ok(problems)
}

pub fn reindex(ctx: &Ctx, _args: &[String]) -> Result<i32> {
    let h = here(ctx)?;
    h.repo.require(ctx, "fsck")?;
    let _lock = h.repo.p.lock_maintenance()?;
    _lock.rebuild_index()?;
    // Layer bases exist on APFS only: elsewhere the table stays empty.
    #[cfg(target_os = "macos")]
    h.repo.p.lock_or_borrow()?.write(|tx| tx.replace_bases(&crate::thin::bases(&h.repo.p)?))?;
    let n = h.repo.p.db.records_count()?;
    outln!(ctx, "index rebuilt from {n} records");
    if !h.repo.p.is_overlay() {
        for name in h.repo.visible_overlay_names(ctx)? {
            // An overlay without a key on this machine has no local project to index.
            let Ok(o) = h.repo.overlay_project(&name) else {
                continue;
            };
            let _l = o.lock_maintenance()?;
            _l.rebuild_index()?;
            let n = o.db.records_count()?;
            outln!(ctx, "overlay {name}: index rebuilt from {n} records");
        }
    }
    Ok(0)
}

fn copy_folder(
    ctx: &Ctx,
    src: &std::path::Path,
    dst: &std::path::Path,
    include_ignored: bool,
    tracked: Option<&BTreeSet<String>>,
) -> Result<usize> {
    let rules = crate::ignore_rules::Rules::new(src);
    let mut n = 0;
    let mut entries = Vec::new();
    crate::privs::as_caller_fs(ctx, || {
        fsutil::walk(src, "", &mut |rel, m| {
            if rel == ".git" || rel.starts_with(".git/") {
                return Ok(false);
            }
            if !include_ignored && rules.ignored(rel, m.is_dir()) && !tracked.is_some_and(|paths| paths.contains(rel)) {
                return Ok(false);
            }
            entries.push((rel.to_string(), m.clone()));
            Ok(true)
        })
    })?;
    // On a store volume that ignores case, README and Readme would become one file.
    fsutil::refuse_case_collisions(dst, entries.iter().map(|(rel, _)| rel.as_str()))?;
    // Names of one file stay names of one file: the first is copied, the others link to it.
    let mut first: std::collections::HashMap<(u64, u64), String> = Default::default();
    // The store is closed to the caller. Open a bounded batch of source files under the
    // caller's credentials, then write through those descriptors with the service's rights.
    // This also keeps Darwin's process-wide effective-id changes on this one thread.
    enum Source {
        Directory,
        File(std::fs::File),
        Symlink(std::path::PathBuf),
    }
    for batch in entries.chunks(64) {
        let sources = crate::privs::as_caller_fs(ctx, || {
            batch
                .iter()
                .map(|(rel, m)| {
                    if m.is_dir() {
                        return Ok(Source::Directory);
                    }
                    let path = fsutil::safe_join(src, rel)?;
                    let m = std::fs::symlink_metadata(&path)?;
                    if m.file_type().is_symlink() {
                        Ok(Source::Symlink(std::fs::read_link(&path)?))
                    } else {
                        fsutil::open_regular(&path).map(Source::File)
                    }
                })
                .collect::<Result<Vec<_>>>()
        })?;
        for ((rel, _), source) in batch.iter().zip(sources) {
            match source {
                Source::Directory => {
                    fsutil::make_parents(dst, &format!("{rel}/x"), None)?;
                    continue;
                }
                Source::Symlink(target) => fsutil::put_symlink(dst, rel, &target)?,
                Source::File(file) => {
                    use std::os::unix::fs::MetadataExt;
                    let m = file.metadata()?;
                    let link = (m.nlink() > 1).then(|| (m.dev(), m.ino()));
                    match link.and_then(|k| first.get(&k)) {
                        Some(first) => {
                            fsutil::make_parents(dst, rel, None)?;
                            std::fs::hard_link(fsutil::safe_join(dst, first)?, fsutil::safe_join(dst, rel)?)?;
                        }
                        None => {
                            fsutil::copy_open_file(&file, dst, rel)?;
                            if let Some(k) = link {
                                first.insert(k, rel.clone());
                            }
                        }
                    }
                }
            }
            n += 1;
        }
    }
    // Set directory modes after their children, so a restrictive mode cannot block the copy.
    for (rel, m) in entries.iter().rev().filter(|(_, m)| m.is_dir()) {
        fsutil::set_mode(dst, rel, m.mode)?;
    }
    Ok(n)
}

fn caller_git(ctx: &Ctx, dir: &std::path::Path, args: &[&str]) -> Result<std::process::Output> {
    let mut command = std::process::Command::new("git");
    command.arg("-c").arg("safe.directory=*").arg("-C").arg(dir).args(args);
    // The caller's choice of git configuration (the global file and its excludes) applies, as in their shell.
    crate::privs::command_as_caller(&mut command, ctx, &crate::privs::pick_env(ctx, &["GIT_CONFIG_GLOBAL", "XDG_CONFIG_HOME"]))?;
    Ok(command.output()?)
}

pub fn init(ctx: &Ctx, args: &[String]) -> Result<i32> {
    if args.iter().any(|a| a == "--from-git") {
        return init_from_git(ctx, args);
    }
    let spec = Spec::new()
        .value("--from")
        .value("--git")
        .value("-b|--branch")
        .value("--line")
        .value("--owner")
        .value("--volume")
        .flag("--include-ignored")
        .flag("--no-objects")
        .flag("--objects")
        .value("-m|--message")
        .flag("-q|--quiet");
    let a = parse(&spec, args)?;
    let name = a
        .pos
        .first()
        .ok_or_else(|| exit(128, "usage: layr init <project> [--from <folder> | --git <url>] [--line main] [--volume <name>] [--objects], or layr init [<project>] --from-git <checkout> [--snapshots]"))?;
    let line_name = a.get("--line").unwrap_or("main").to_string();
    let owner = match a.get("--owner") {
        Some(o) if ctx.caller.is_root() => o.parse::<u32>().or_else(|_| -> Result<u32> {
            match crate::sys::user_by_name(o) {
                Some(u) => Ok(u.uid),
                None => {
                    bail!("unknown user {o}");
                }
            }
        })?,
        Some(_) => return Err(exit(128, "fatal: only root can create a project for another user")),
        None => ctx.caller.uid,
    };
    let owner_ids = (owner, crate::ctx::Caller::from_uid(owner).gid);
    let actor = ctx.actor();
    // A missing source is an error, not an empty project. Checked before the project folder exists.
    if let Some(from) = a.get("--from") {
        let src = if from.starts_with('/') { std::path::PathBuf::from(from) } else { ctx.cwd.join(from) };
        if !crate::privs::as_caller_fs(ctx, || Ok(src.is_dir()))? {
            return Err(exit(128, format!("fatal: not a folder: {}", src.display())));
        }
    }
    // Project::create makes the folder or fails without changing an existing one. From here on,
    // the failure cleanup below removes the folder that this call made.
    let p = Project::create_on(
        &ctx.store,
        name,
        a.get("--volume"),
        &actor,
        serde_json::json!({"access": {format!("user:{owner}"): "admin"}, "protect": {"main": {}}}),
    )?;
    let dir = p.dir.clone();
    let repo = Repo { restore_from_remote: true, p, ctx: Some(ctx) };
    // The last step of every path: the line of the new state. Runs under the project lock.
    let finish = |locked: &crate::store::LockedProject<'_>, state: String| -> Result<(Line, String)> {
        let l = repo.create_line(locked, ctx, &line_name, &state, owner)?;
        Ok((l, state))
    };
    let res = (|| -> Result<(Line, String)> {
        let _lock = repo.p.lock_maintenance()?;
        let objects = a.has("--objects") && !a.has("--no-objects");
        // v2 object storage stays opt-in until every command reads object-only states
        // (export, sync, project copy and the cache paths still need native copies).
        if objects {
            crate::objstore::enable(&_lock, ctx, &repo)?;
        }
        let work = repo.p.work_dir().join(crate::store::temp_name());
        let mut cleanup = crate::repo::Temp::empty(work.clone())?;
        let mut parents = Vec::new();
        let mut msg = a.get("-m").unwrap_or("initial state").to_string();
        if let Some(url) = a.get("--git") {
            set_config(&_lock, ctx, &repo, "remote.origin.url", serde_json::json!(url))?;
            let refs = crate::gitbridge::fetch(ctx, &repo, "origin")?;
            let branch = a.get("-b").map(|s| s.to_string()).or_else(|| default_branch(&repo)).unwrap_or_else(|| "main".into());
            let state = refs
                .iter()
                .find(|(b, _)| b == &format!("origin/{branch}") || b.ends_with(&format!("/{branch}")))
                .map(|x| x.1.clone());
            let state = state.ok_or_else(|| exit(128, format!("fatal: remote has no branch '{branch}'")))?;
            let (st, _) = crate::gitbridge::import_commit(ctx, &repo, &state, &format!("origin/{branch}"))?;
            // The line starts at this commit: its tree is built now (the others are built on read).
            crate::gitbridge::build_tree(&repo, &st, None, Some(owner_ids))?;
            drop(cleanup);
            return finish(&_lock, st);
        }
        if let Some(from) = a.get("--from") {
            let src = if from.starts_with('/') { std::path::PathBuf::from(from) } else { ctx.cwd.join(from) };
            if src.join(".git").exists() {
                // Keep the git history: the store gets the folder's objects; the state of the
                // folder's HEAD is the parent of the folder content.
                let s = crate::gitbridge::init_store(&repo)?;
                let url = caller_git(ctx, &src, &["config", "--get", "remote.origin.url"])
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .filter(|s| !s.is_empty());
                set_config(&_lock, ctx, &repo, "remote.local.url", serde_json::json!(src.to_string_lossy()))?;
                if let Some(u) = &url {
                    set_config(&_lock, ctx, &repo, "remote.origin.url", serde_json::json!(u))?;
                }
                let refs = crate::gitbridge::fetch(ctx, &repo, "local")?;
                let head = caller_git(ctx, &src, &["rev-parse", "HEAD"])?;
                let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
                let branch = caller_git(ctx, &src, &["rev-parse", "--abbrev-ref", "HEAD"])?;
                let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
                let _ = (s, refs);
                if !head.is_empty() && head != "HEAD" {
                    // Keep force-added paths and their parents even when ignore rules match.
                    let tracked = caller_git(ctx, &src, &["ls-tree", "-r", "-t", "-z", "--name-only", &head])?;
                    if !tracked.status.success() {
                        bail!("cannot list source HEAD paths: {}", String::from_utf8_lossy(&tracked.stderr));
                    }
                    let tracked: BTreeSet<String> = tracked
                        .stdout
                        .split(|b| *b == 0)
                        .filter(|p| !p.is_empty())
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .collect();
                    // Copy as the caller, then freeze the bytes used by both the HEAD import
                    // and the folder content. A source edit cannot race the blob comparison.
                    let tmp = repo.p.work_dir().join(crate::store::temp_name());
                    let _t2 = crate::repo::Temp::empty(tmp.clone())?;
                    copy_folder(ctx, &src, &tmp, a.has("--include-ignored"), Some(&tracked))?;
                    let snap = repo.temp_snapshot(&tmp, true)?;
                    let (st, _) = crate::gitbridge::import_commit(ctx, &repo, &head, &format!("local/{branch}"))?;
                    // The line starts at the HEAD commit: its tree is built now, from the folder copy.
                    crate::gitbridge::build_tree(&repo, &st, Some(&snap.path), Some(owner_ids))?;
                    parents.push(st.clone());
                    // The folder content on top (unsaved changes, if any).
                    drop(cleanup);
                    cleanup = crate::repo::Temp::source(&repo.state_src(&st)?, work.clone(), crate::fs::Protection::Writable)?;
                    let imported = repo.state_root(&st)?;
                    let diffs = changes::file_changes(&imported, &snap.path);
                    // Different file systems give no common lineage: compare by walking instead.
                    let _ = diffs;
                    let mut changed = false;
                    let mut seen = BTreeSet::new();
                    let mut files = Vec::new();
                    fsutil::walk(&snap.path, "", &mut |rel, m| {
                        seen.insert(rel.to_string());
                        files.push((rel.to_string(), m.mode, m.is_dir()));
                        Ok(true)
                    })?;
                    let mut gone = Vec::new();
                    fsutil::walk(&imported, "", &mut |rel, _| {
                        if !skip_path(rel) && !seen.contains(rel) {
                            gone.push(rel.to_string());
                        }
                        Ok(true)
                    })?;
                    let mut copies = Vec::new();
                    let mut directories = Vec::new();
                    for (rel, mode, is_dir) in &files {
                        if !fsutil::same_entry(&imported, rel, &snap.path, rel, None)?
                            || fsutil::lmeta(&imported, rel).map(|x| x.mode != *mode).unwrap_or(true)
                        {
                            if *is_dir {
                                directories.push(rel.clone());
                            } else {
                                copies.push(rel.clone());
                            }
                        }
                    }
                    // A tracked file that differs from its blob only by the line endings of Git's conversion (`eol=crlf`
                    // in .gitattributes) is not an unsaved change: `git status` shows it clean. The state
                    // keeps the blob bytes, so the line folder gets them too. Git decides which paths really changed.
                    // Only bytes: a mode that differs (a group-writable file) stays a change of the folder.
                    let same_mode = |p: &str| match (fsutil::lmeta(&imported, p), fsutil::lmeta(&snap.path, p)) {
                        (Some(x), Some(y)) => x.mode == y.mode,
                        _ => false,
                    };
                    let converted: Vec<String> =
                        copies.iter().filter(|p| tracked.contains(*p) && same_mode(p)).cloned().collect();
                    if !converted.is_empty() {
                        // Every path that git itself calls changed, with no pathspec: `git diff` takes no pathspec file,
                        // and thousands of paths on the command line would pass ARG_MAX. The checkout is clean (init
                        // refuses another), so the list is short.
                        let out = caller_git(ctx, &src, &["diff", "--name-only", "-z", "HEAD"])?;
                        if !out.status.success() {
                            bail!("cannot compare the checkout with HEAD: {}", String::from_utf8_lossy(&out.stderr).trim());
                        }
                        let real: BTreeSet<String> = out
                            .stdout
                            .split(|b| *b == 0)
                            .filter(|p| !p.is_empty())
                            .map(|p| String::from_utf8_lossy(p).into_owned())
                            .collect();
                        // Only line endings: the folder's bytes with CRLF turned into LF are the blob. Any other filter
                        // (Git LFS keeps a pointer as the blob and the content on disk) stays a change of the folder,
                        // so its content is saved, not replaced by the blob.
                        let crlf_only = |p: &str| -> bool {
                            let (Ok(blob), Ok(disk)) =
                                (std::fs::read(imported.join(p)), std::fs::read(snap.path.join(p)))
                            else {
                                return false;
                            };
                            let mut lf = Vec::with_capacity(disk.len());
                            let mut i = 0;
                            while i < disk.len() {
                                if disk[i] == b'\r' && disk.get(i + 1) == Some(&b'\n') {
                                    i += 1;
                                    continue;
                                }
                                lf.push(disk[i]);
                                i += 1;
                            }
                            lf == blob
                        };
                        let normalized: BTreeSet<String> =
                            converted.into_iter().filter(|p| !real.contains(p) && crlf_only(p)).collect();
                        copies.retain(|p| !normalized.contains(p));
                        // On stderr even with -q: `init --from-git` runs this step quietly, and the note must reach the user.
                        if !normalized.is_empty() {
                            eprintln!(
                                "note: {} path(s) differ from their Git blobs only by line endings that .gitattributes converts: the line keeps the blob bytes",
                                normalized.len()
                            );
                        }
                    }
                    // This private tree has no user file handles to preserve. Remove replaced
                    // entries too, so APFS can clone the current bytes into new inodes.
                    let replaced_directories: Vec<&String> =
                        directories.iter().filter(|p| fsutil::lmeta(&imported, p).is_some_and(|m| !m.is_dir())).collect();
                    let gone_paths: Vec<&str> =
                        gone.iter().chain(&copies).chain(replaced_directories).map(String::as_str).collect();
                    // Apply directory modes last, from children to parents. Existing directories
                    // keep unchanged children when only their mode differs.
                    let copy_paths: Vec<&str> = copies.iter().chain(directories.iter().rev()).map(String::as_str).collect();
                    fsutil::replace_entries(&snap.path, &work, &gone_paths, &copy_paths, None)?;
                    changed |= !copies.is_empty() || !directories.is_empty() || !gone.is_empty();
                    if !changed {
                        drop(cleanup);
                        return finish(&_lock, st);
                    }
                    msg = "unsaved changes of the imported folder".into();
                } else {
                    copy_folder(ctx, &src, &work, a.has("--include-ignored"), None)?;
                }
            } else {
                copy_folder(ctx, &src, &work, a.has("--include-ignored"), None)?;
            }
        }
        // The state stays the service's (no store file belongs to the user, t98); the line
        // made from it below belongs to the intended owner.
        let st = repo.new_state(ctx, &work, StateKind::Commit, parents, &msg, None)?;
        #[cfg(target_os = "linux")]
        let st = {
            let mut st = st;
            if objects && a.get("--from").is_some() && st.parents.is_empty() {
                crate::objstore::record_initial_state(&_lock, &mut st)?;
            }
            st
        };
        let mut rec = crate::model::DraftRecord::new("commit");
        rec.states.push(st.clone());
        repo.commit_record(&_lock, ctx, rec)?;
        drop(cleanup);
        finish(&_lock, st.id)
    })();
    let (l, state) = match res {
        Ok(x) => x,
        Err(e) => {
            // Close the database first: an open file keeps its overlay mount busy (OverlayFS).
            drop(repo);
            // Remove the folder this call made, with its subvolumes. The error of the step is kept.
            if let Err(c) = crate::fs::remove(&dir) {
                return Err(e.context(format!("cannot remove {}: {c:#}", dir.display())));
            }
            return Err(e);
        }
    };
    if !a.has("-q") {
        outln!(
            ctx,
            "Initialized project {name}: line {} at {} (state {})",
            l.name,
            repo.working(&l).display(),
            ids::short(&state)
        );
    } else {
        outln!(ctx, "{}", repo.working(&l).display());
    }
    Ok(0)
}

/// `layr init [<project>] --from-git <checkout>`: a project from a Git checkout, in place. The
/// history comes from the folder (no network): its branches as `local/<branch>`, the branches of
/// its `origin` as `origin/<branch>` (imported on first use), and the line of its current branch
/// starts at HEAD. Ignored `target` (next to Cargo.toml) and `node_modules` (next to package.json)
/// folders become cache paths; their old output stays in the checkout backup and the line starts cold.
/// The checkout is kept as
/// `<checkout>.before-layr` and the line moves to the checkout's path. Refused: uncommitted
/// changes, more than one worktree, another file system.
fn init_from_git(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().value("--from-git").value("--line").value("--volume").flag("--snapshots").flag("-q|--quiet");
    let a = parse(&spec, args)?;
    let usage = "usage: layr init [<project>] --from-git <checkout> [--line <name>] [--snapshots]";
    let from = a.get("--from-git").ok_or_else(|| exit(128, usage))?;
    let src = if from.starts_with('/') { std::path::PathBuf::from(from) } else { ctx.cwd.join(from) };
    let src = crate::privs::as_caller_fs(ctx, || Ok(src.canonicalize()?))
        .map_err(|_| exit(128, format!("fatal: not a folder: {from}")))?;
    let git_text = |args: &[&str]| -> Result<String> {
        let out = caller_git(ctx, &src, args)?;
        if !out.status.success() {
            bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    };
    // Checks before anything changes.
    // The git error says why: no checkout, or a git that does not run.
    let top = git_text(&["rev-parse", "--show-toplevel"])
        .map_err(|e| exit(128, format!("fatal: {} is not a Git checkout: {e:#}", src.display())))?;
    if std::path::Path::new(&top).canonicalize().ok().as_deref() != Some(src.as_path()) {
        return Err(exit(128, format!("fatal: {} is inside the checkout {top}; give its top folder", src.display())));
    }
    let dirty = git_text(&["status", "--porcelain"])?;
    if !dirty.is_empty() {
        let paths: Vec<&str> = dirty.lines().map(|l| l.get(3..).unwrap_or(l)).collect();
        let more = if paths.len() > 5 { format!(" and {} more", paths.len() - 5) } else { String::new() };
        return Err(exit(
            1,
            format!(
                "error: {} has uncommitted changes: {}{more}; commit, stash or move them away, then run the command again",
                src.display(),
                paths.iter().take(5).copied().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    let worktrees: Vec<String> = git_text(&["worktree", "list", "--porcelain"])?
        .lines()
        .filter_map(|l| l.strip_prefix("worktree ").map(String::from))
        .collect();
    if worktrees.len() > 1 {
        return Err(exit(
            1,
            format!(
                "error: the checkout has {} more worktree(s) ({}); save their work to branches and remove them (git worktree remove), then run the command again",
                worktrees.len() - 1,
                worktrees[1..].join(", ")
            ),
        ));
    }
    let backup = src.with_file_name(format!("{}.before-layr", src.file_name().unwrap_or_default().to_string_lossy()));
    if backup.exists() {
        return Err(exit(1, format!("error: {} exists; move it away first", backup.display())));
    }
    if !crate::fs::same_filesystem(&src, &ctx.store.root.join("projects"))? {
        let root = ctx.store.root.canonicalize().unwrap_or_else(|_| ctx.store.root.clone());
        return Err(super::branch::cross_volume_error(&src, &root));
    }
    let name = a.pos.first().cloned().unwrap_or_else(|| src.file_name().unwrap_or_default().to_string_lossy().into_owned());
    let branch = git_text(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    let line_name = a.get("--line").map(String::from).unwrap_or_else(|| {
        if branch == "HEAD" || crate::store::check_name("line", &branch).is_err() {
            "main".to_string()
        } else {
            branch.clone()
        }
    });
    let caches = git_caches(ctx, &src)?;
    // Git ignores files through `.git/info/exclude` and the user's `core.excludesFile` too. The import
    // reads the checkout's `.git/info/exclude`, so the user's patterns go there first; the project
    // keeps all of them as `ignore.local` for the `.git` folders of its lines.
    let local = local_excludes(&src, &git_text(&["config", "--path", "--get", "core.excludesFile"]).unwrap_or_default(), ctx)?;

    // The project and its line, from the folder and its history (the `--from` path).
    let mut init_args =
        vec![name.clone(), "--from".into(), src.to_string_lossy().into_owned(), "--line".into(), line_name.clone(), "-q".into()];
    if let Some(v) = a.get("--volume") {
        init_args.extend(["--volume".into(), v.to_string()]);
    }
    init(ctx, &init_args)?;
    let repo = Repo::open(ctx, &name)?;
    let line = repo.line(&line_name)?;
    let w = repo.working(&line);
    let tracking = crate::gitbridge::fetch_tracking(ctx, &repo, &src, "origin").unwrap_or_default();
    if !local.is_empty() {
        set_config(&repo.p.lock_maintenance()?, ctx, &repo, "ignore.local", serde_json::json!(local))?;
        let exclude = w.join(crate::ignore_rules::LOCAL_EXCLUDE);
        if exclude.parent().is_some_and(|p| p.is_dir()) {
            std::fs::write(&exclude, local.iter().map(|p| format!("{p}\n")).collect::<String>())?;
        }
    }
    // The folder of the `local` remote is the kept checkout.
    set_config(&repo.p.lock_maintenance()?, ctx, &repo, "remote.local.url", serde_json::json!(backup.to_string_lossy()))?;
    if !caches.is_empty() {
        // Keep unknown live output in the original checkout/backup. The moved line establishes
        // new cold folders at its final path; importing bytes cannot establish their provenance.
        set_config(&repo.p.lock_maintenance()?, ctx, &repo, "regenerable", serde_json::json!(caches))?;
    }
    let layr = std::env::current_exe()?;
    // In a line folder a command finds its line; elsewhere it needs the project.
    let run = |dir: &std::path::Path, args: &[&str]| -> Result<()> {
        let mut command = std::process::Command::new(&layr);
        command.args(args).current_dir(dir);
        if !dir.starts_with(&w) && !dir.starts_with(&src) {
            command.env("LAYR_PROJECT", &name);
        }
        let out = command.output()?;
        if !out.status.success() {
            bail!("layr {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    // In place: the checkout is kept beside, and the line takes its path.
    std::fs::rename(&src, &backup)?;
    if let Err(e) = run(&ctx.store.root, &["line", "move", &line_name, &src.to_string_lossy()]) {
        let _ = std::fs::rename(&backup, &src);
        return Err(e.context(format!("the line stays at {}; the checkout is back at {}", w.display(), src.display())));
    }
    if !a.has("--snapshots") {
        if let Err(e) = run(&ctx.store.root, &["migrate", &name, "--delete-old", "--new-project"]) {
            eprintln!("warning: project {name} keeps snapshot storage (v1); `layr migrate` moves it later: {e:#}");
        } else if let Err(e) = run(&src, &["gc", "-q"]) {
            // The files of the history then live once, in the object store (docs/git-on-objects.md).
            eprintln!("warning: the git store of {name} keeps its blobs until `layr gc`: {e:#}");
        }
    }
    if !a.has("-q") {
        let locals = git_text(&["-C", &backup.to_string_lossy(), "for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"])
            .unwrap_or_default();
        outln!(
            ctx,
            "Project {name}: line {line_name} at {} (Git HEAD {})",
            src.display(),
            &git_text(&["-C", &backup.to_string_lossy(), "rev-parse", "--short", "HEAD"]).unwrap_or_default()
        );
        outln!(ctx, "Local branches: {}", locals.lines().map(|b| format!("local/{b}")).collect::<Vec<_>>().join(", "));
        outln!(
            ctx,
            "Branches of origin: {} (imported on first use)",
            tracking.iter().filter(|(n, _)| !n.ends_with("/HEAD")).count()
        );
        if !caches.is_empty() {
            outln!(ctx, "Cache folders: {}", caches.join(", "));
        }
        outln!(ctx, "The Git checkout is kept at {}; remove it when the line works.", backup.display());
    }
    Ok(0)
}

/// The local ignore patterns of the checkout `src`: its `.git/info/exclude` and the user's excludes file
/// (`core.excludesFile` = `configured`, else `$XDG_CONFIG_HOME/git/ignore` or `~/.config/git/ignore`). The
/// user's patterns are added to the checkout's `.git/info/exclude` (once), so the import ignores what git
/// ignores. Returns the patterns, without comments and blank lines.
fn local_excludes(src: &std::path::Path, configured: &str, ctx: &Ctx) -> Result<Vec<String>> {
    let home = ctx.env("HOME").map(std::path::PathBuf::from);
    let global = if !configured.trim().is_empty() {
        Some(std::path::PathBuf::from(configured.trim()))
    } else {
        ctx.env("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or(home.map(|h| h.join(".config"))).map(|c| c.join("git/ignore"))
    };
    let patterns = |text: &str| -> Vec<String> {
        text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(String::from).collect()
    };
    let exclude = src.join(crate::ignore_rules::LOCAL_EXCLUDE);
    let mut text = std::fs::read_to_string(&exclude).unwrap_or_default();
    let have = patterns(&text);
    let add: Vec<String> = global
        .and_then(|g| std::fs::read_to_string(g).ok())
        .map(|g| patterns(&g).into_iter().filter(|p| !have.contains(p)).collect())
        .unwrap_or_default();
    if !add.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("# Added by layr init --from-git from core.excludesFile\n");
        for p in &add {
            text.push_str(p);
            text.push('\n');
        }
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&exclude, &text)?;
    }
    Ok(patterns(&text))
}

/// Ignored adapter-owned output folders of a checkout, at most three levels deep.
fn git_caches(ctx: &Ctx, src: &std::path::Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    fn scan(dir: &std::path::Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if !t.is_dir() {
                continue;
            }
            let n = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") };
            match crate::cache_hook::import(&e.path()) {
                layr_adapter::Import::Cache => {
                    out.push(r);
                    continue;
                }
                layr_adapter::Import::Ignore => continue,
                layr_adapter::Import::Other => {}
            }
            if n == ".git" || depth == 0 {
                continue;
            }
            scan(&e.path(), &r, depth - 1, out);
        }
    }
    crate::privs::as_caller_fs(ctx, || {
        scan(src, "", 3, &mut found);
        Ok(())
    })?;
    let mut out = Vec::new();
    for c in found {
        if caller_git(ctx, src, &["check-ignore", "-q", &c])?.status.success() {
            out.push(c);
        }
    }
    out.sort();
    Ok(out)
}

fn default_branch(repo: &Repo) -> Option<String> {
    let s = crate::gitbridge::store(repo);
    let out = crate::gitbridge::git_out(&s, &["for-each-ref", "--format=%(refname:strip=3)", "refs/remotes/origin/"]).ok()?;
    let names: Vec<&str> = out.lines().collect();
    for want in ["main", "master", "trunk"] {
        if names.contains(&want) {
            return Some(want.to_string());
        }
    }
    names.first().map(|s| s.to_string())
}

pub fn projects(ctx: &Ctx, _args: &[String]) -> Result<i32> {
    for n in ctx.store.project_names()? {
        match Repo::open(ctx, &n) {
            Ok(r) => {
                let lines = r.lines()?.len();
                outln!(ctx, "{n}\t{lines} line(s)\t{}", r.p.dir.display());
            }
            Err(_) => continue,
        }
    }
    Ok(0)
}

pub fn config(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().flag("-l|--list").value("--get").value("--unset").flag("--json").flag("--local");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    if a.has("--local") {
        return super::checks::local_config(ctx, repo, &a);
    }
    if a.has("-l") || (a.pos.is_empty() && !a.has("--get") && !a.has("--unset")) {
        for (k, v) in repo.p.db.config_all()? {
            outln!(ctx, "{k}={v}");
        }
        return Ok(0);
    }
    if let Some(k) = a.get("--get").or(if a.pos.len() == 1 { Some(a.pos[0].as_str()) } else { None }) {
        let mut value = repo.p.config_value(k)?;
        if let Some(rest) = k.strip_prefix("overlay.") {
            let name = rest.split('.').next().unwrap_or("");
            if repo.overlay_info(name)?.is_some_and(|i| i.hidden) {
                value = if repo.reads_overlay(name, ctx.caller.uid, ctx.caller.gid)? {
                    repo.overlay_project(name)?.db.overlay_config(k)?
                } else {
                    None
                };
            }
        }
        return match value {
            Some(v) => {
                match v.as_str() {
                    Some(s) => outln!(ctx, "{s}"),
                    None => outln!(ctx, "{v}"),
                }
                Ok(0)
            }
            None => Ok(1),
        };
    }
    let key = a.get("--unset").unwrap_or_else(|| a.pos.first().map(|s| s.as_str()).unwrap_or(""));
    if matches!(key, "checks.runner" | "checks.privileged-runner") {
        return Err(exit(128, format!("{key} is machine-local; use config --local")));
    }
    repo.require(ctx, if policy_key(key) { "access" } else { "config" })?;
    if (key == "admin" || key == "lead") && !ctx.caller.is_root() {
        return Err(exit(1, format!("permission denied: only root changes '{key}'")));
    }
    let _lock = repo.p.lock_maintenance()?;
    if let Some(k) = a.get("--unset") {
        set_config(&_lock, ctx, repo, k, serde_json::Value::Null)?;
        return Ok(0);
    }
    let (k, v) = (&a.pos[0], a.pos[1..].join(" "));
    let command = ["check.", "derive.command.", "merge.driver.", "merge.verify."].iter().any(|prefix| k.starts_with(prefix));
    let val =
        if command { serde_json::Value::String(v) } else { serde_json::from_str(&v).unwrap_or(serde_json::Value::String(v)) };
    super::checks::validate_config(k, &val)?;
    if k == "queue.probes" && !val.is_null() && !val.is_boolean() {
        return Err(exit(128, "queue.probes must be true or false"));
    }
    if k == "requests.remote" && !val.is_null() && !val.as_str().is_some_and(|v| !v.is_empty()) {
        return Err(exit(128, format!("{k} must be the name of a remote")));
    }
    if k == "queue.push" && !val.is_null() && !val.as_str().is_some_and(|v| v.split(',').any(|n| !n.trim().is_empty())) {
        return Err(exit(128, "queue.push must be a comma-separated list of remotes"));
    }
    if k.starts_with("remote.")
        && k.ends_with(".push")
        && !val.is_null()
        && !matches!(val.as_str(), Some("required" | "optional" | "off"))
    {
        return Err(exit(128, format!("{k} must be required, optional or off")));
    }
    if k == "queue.run" && !val.is_null() {
        let value = val.as_str().ok_or_else(|| exit(128, "queue.run must be a comma-separated list of line names"))?;
        for name in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            crate::store::check_name("line", name)?;
        }
    }
    set_config(&_lock, ctx, repo, k, val)?;
    drop(_lock);
    if matches!(k.as_str(), "regenerable" | "cache.portable" | "cache.location-bound") {
        for line in repo.lines()? {
            if repo.working(&line).is_dir() {
                repo.initialize_missing_caches(&line)?;
            }
        }
    }
    if POLICY_KEYS.contains(&k.as_str()) {
        crate::gitbridge::sync_store_access(repo)?;
    }
    Ok(0)
}

/// Settings that decide who may do what: changing them is the `access` action.
const POLICY_KEYS: &[&str] = &["access", "grants", "deny", "protect", "members", "admin", "lead"];

/// A named check's command belongs to the protection rules that name it (`check.<name>`).
fn policy_key(key: &str) -> bool {
    POLICY_KEYS.contains(&key) || key.starts_with("check.") || key.starts_with("checks.") || key == "registry.tokens"
}

/// `layr access`: roles and deny rules (docs/design.md, section 3).
pub fn access(ctx: &Ctx, args: &[String]) -> Result<i32> {
    if args.first().map(String::as_str) == Some("token") {
        return super::oci::token(ctx, &args[1..]);
    }
    use crate::access::{action_role, parse_principal, show_principal, Role, ACTIONS};
    let h = here(ctx)?;
    let repo = &h.repo;
    let sub = args.first().map(|s| s.as_str()).unwrap_or("list");
    let rest = args.get(1..).unwrap_or(&[]);
    let principal = |s: Option<&String>| -> Result<String> {
        let s =
            s.ok_or_else(|| exit(128, "usage: layr access (grant|revoke|deny|allow|check) <user|@group|uid:N|gid:N|*> ..."))?;
        parse_principal(s).ok_or_else(|| exit(128, format!("fatal: unknown user or group '{s}'")))
    };
    let pol = repo.policy();
    match sub {
        "grant" | "revoke" if rest.get(1).map(String::as_str) == Some("trust") => delegate(ctx, repo, sub == "revoke", rest),
        "person-key" if rest.len() == 2 => {
            repo.require(ctx, "access")?;
            let login = &rest[0];
            if !layr_store::person::login_name(login) {
                bail!("invalid person login");
            }
            layr_store::person::verifying_key(&rest[1])?;
            let _lock = repo.p.lock_maintenance()?;
            let mut pins = repo.p.config_value("person.keys")?.unwrap_or_else(|| serde_json::json!({}));
            pins[login] = serde_json::json!(rest[1]);
            set_config(&_lock, ctx, repo, "person.keys", pins)?;
            outln!(ctx, "pinned person {login}");
            Ok(0)
        }
        "list" => {
            for (k, r) in &pol.access {
                outln!(ctx, "{}\t{}", show_principal(k), r.name());
            }
            for (k, (r, end)) in &pol.grants {
                outln!(ctx, "{}\t{}\tuntil {}", show_principal(k), r.name(), fmt_time(*end));
            }
            for (k, v) in &pol.deny {
                outln!(ctx, "{}	deny {}", show_principal(k), v.join(" "));
            }
            Ok(0)
        }
        "check" => {
            // Explain a decision: `layr access check <principal> <action>`.
            let k = principal(rest.first())?;
            let action = rest.get(1).ok_or_else(|| exit(128, "usage: layr access check <principal> <action>"))?;
            if action_role(action).is_none() {
                return Err(exit(128, format!("fatal: unknown action '{action}'")));
            }
            let who = match k.strip_prefix("user:").and_then(|u| u.parse::<u32>().ok()) {
                Some(uid) => crate::access::Who::of(uid, crate::ctx::Caller::from_uid(uid).gid),
                None => return Err(exit(128, "fatal: check takes a user")),
            };
            match pol.check(&who, action) {
                Ok(()) => outln!(ctx, "allowed: {} is {}", show_principal(&k), pol.role(&who).name()),
                Err(e) => outln!(ctx, "refused: {e}"),
            }
            Ok(0)
        }
        "grant" | "revoke" | "deny" | "allow" => {
            repo.require(ctx, "access")?;
            let k = principal(rest.first())?;
            let _lock = repo.p.lock_maintenance()?;
            let pol = repo.policy();
            match sub {
                "grant" => {
                    let role = rest.get(1).and_then(|r| Role::parse(r)).ok_or_else(|| {
                        exit(128, "usage: layr access grant <principal> (reader|writer|maintainer|admin) [--until <30m|2h|1d>]")
                    })?;
                    let mut pol = pol.clone();
                    match rest.iter().position(|x| x == "--until") {
                        Some(i) => {
                            // A role for a time adds to the principal's role and ends by itself.
                            let d = rest.get(i + 1).ok_or_else(|| exit(128, "usage: --until <30m|2h|1d>"))?;
                            pol.grants.insert(k, (role, ids::now_ms() + duration_ms(d)?));
                            set_config(&_lock, ctx, repo, "grants", pol.grants_json())?;
                        }
                        None => {
                            pol.access.insert(k, role);
                            set_config(&_lock, ctx, repo, "access", pol.access_json())?;
                        }
                    }
                }
                "revoke" => {
                    let mut pol = pol.clone();
                    if pol.grants.remove(&k).is_some() {
                        set_config(&_lock, ctx, repo, "grants", pol.grants_json())?;
                    }
                    pol.access.remove(&k);
                    set_config(&_lock, ctx, repo, "access", pol.access_json())?;
                }
                _ => {
                    let actions: Vec<String> = rest[1..].to_vec();
                    if actions.is_empty() {
                        return Err(exit(128, format!("usage: layr access {sub} <principal> <action>...")));
                    }
                    for x in &actions {
                        if x != "*" && action_role(x).is_none() {
                            let known: Vec<&str> = ACTIONS.iter().map(|(a, _)| *a).collect();
                            return Err(exit(128, format!("fatal: unknown action '{x}' (known: {})", known.join(", "))));
                        }
                    }
                    let mut d = pol.deny.clone();
                    let e = d.entry(k.clone()).or_default();
                    if sub == "deny" {
                        for x in actions {
                            if !e.contains(&x) {
                                e.push(x);
                            }
                        }
                    } else {
                        e.retain(|x| !actions.contains(x));
                    }
                    if e.is_empty() {
                        d.remove(&k);
                    }
                    set_config(&_lock, ctx, repo, "deny", serde_json::to_value(d)?)?;
                }
            }
            crate::gitbridge::sync_store_access(repo)?;
            Ok(0)
        }
        _ => Err(exit(128, "usage: layr access [list|grant|revoke|deny|allow|check] ...")),
    }
}

/// `layr access grant machine:<broker> trust --max-hours <n> [--role reader|writer] [--overlays a,b] [--name-prefix p]`
/// and `layr access revoke machine:<broker> trust` (docs/ci-trust.md): a `trust.delegate` record. The broker then
/// trusts other machines with `remote trust --expires`, and those trusts count only inside the delegation.
fn delegate(ctx: &Ctx, repo: &crate::repo::Repo, revoke: bool, rest: &[String]) -> Result<i32> {
    let spec = Spec::new().value("--max-hours").value("--role").value("--overlays").value("--name-prefix").flag("--json");
    let a = parse(&spec, rest)?;
    repo.require(ctx, "access")?;
    let usage = "usage: layr access grant machine:<id|name> trust --max-hours <n> [--role reader|writer] [--overlays a,b] [--name-prefix p]";
    let who = a.pos.first().and_then(|p| p.strip_prefix("machine:")).ok_or_else(|| exit(128, usage))?;
    let broker = if crate::model::is_uuid(who) {
        who.to_string()
    } else {
        repo.p.db.machine_by_name(who)?.ok_or_else(|| exit(128, format!("unknown machine {who}")))?
    };
    if repo.p.db.trusted(&broker)?.is_none() {
        return Err(exit(128, format!("machine {} is not trusted", ids::short(&broker))));
    }
    let mut data = serde_json::json!({"machine": broker});
    if revoke {
        data["revoked"] = serde_json::json!(true);
    } else {
        let hours: i64 = a.get("--max-hours").and_then(|h| h.parse().ok()).filter(|h| *h > 0).ok_or_else(|| exit(128, usage))?;
        let role = a.get("--role").unwrap_or("reader");
        // A merge machine comes only from a full machine's own trust, never from a broker (docs/ci-trust.md).
        use layr_store::trust::Role;
        if !matches!(Role::parse(role), Some(Role::Reader | Role::Writer)) {
            return Err(exit(128, format!("--role {role}: use reader or writer")));
        }
        data["max_hours"] = serde_json::json!(hours);
        data["role"] = serde_json::json!(role);
        if let Some(list) = a.get("--overlays") {
            let names: Vec<&str> = list.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
            for name in &names {
                if repo.overlay_info(name)?.is_none() {
                    return Err(exit(128, format!("unknown overlay {name}")));
                }
            }
            data["overlays"] = serde_json::json!(names);
        }
        if let Some(prefix) = a.get("--name-prefix") {
            data["name_prefix"] = serde_json::json!(prefix);
        }
    }
    {
        let _lock = repo.p.lock_maintenance()?;
        let mut record = crate::model::DraftRecord::new("trust.delegate");
        record.data = data.clone();
        _lock.append(record, &ctx.actor())?;
    }
    if a.has("--json") {
        outln!(ctx, "{data}");
    } else if revoke {
        outln!(ctx, "machine {} trusts no other machine", ids::short(&broker));
    } else {
        outln!(ctx, "machine {} may trust other machines for at most {} h", ids::short(&broker), data["max_hours"]);
    }
    Ok(0)
}

/// `layr approve [<rev>] [--withdraw]`: approve an exact state (or withdraw the approval). A
/// protection rule can require approvals of the state a merge takes (`--approvals`).
pub fn approve(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = Spec::new().flag("--withdraw").flag("-q|--quiet").value("--declassify").flag("--json");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    let state = revs::resolve_state(repo, h.line.as_ref(), a.pos.first().map(|s| s.as_str()).unwrap_or("head"))?;
    if a.pos.len() > 1 {
        bail!("usage: layr approve [--declassify <path>@<id>] <rev>");
    }
    if a.has("--withdraw") && a.has("--declassify") {
        bail!("--withdraw and --declassify cannot be combined");
    }
    let s = repo.state(&state)?;
    let _lock = repo.p.lock_maintenance()?;
    let withdraw = a.has("--withdraw");
    let mut rec = match a.get("--declassify") {
        Some(scope) => crate::secrets::declassify(ctx, repo, scope, &state)?,
        None => super::attest::record(repo, &state, if withdraw { "revoke" } else { "approval" }, b"")?,
    };
    if withdraw {
        rec.data["revokes"] = serde_json::json!(repo.p.db.own_attestations(
            &state,
            &repo.p.store.machine.id,
            Some(ctx.caller.uid),
            Some("approval")
        )?);
    }
    let rec = repo.commit_record(&_lock, ctx, rec)?;
    if a.has("--json") {
        outln!(ctx, "{}", rec.data);
    } else if !a.has("-q") {
        let what = if withdraw { "Withdrew the approval of" } else { "Approved" };
        outln!(ctx, "{what} state {} {}", ids::short(&state), s.message.lines().next().unwrap_or(""));
    }
    Ok(0)
}

/// A duration: `90s`, `30m`, `2h`, `1d`.
pub(crate) fn duration_ms(s: &str) -> Result<i64> {
    let (n, unit) = s.split_at(s.len().saturating_sub(1));
    let n: i64 = n.parse().map_err(|_| exit(128, format!("fatal: bad duration '{s}' (for example 30m, 2h, 1d)")))?;
    let k = match unit {
        "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(exit(128, format!("fatal: bad duration '{s}' (for example 30m, 2h, 1d)"))),
    };
    Ok(n.saturating_mul(k))
}

/// `layr protect`: protection rules of line name patterns.
pub fn protect(ctx: &Ctx, args: &[String]) -> Result<i32> {
    use crate::access::{Role, RuleSpec};
    let spec = Spec::new()
        .value("--update")
        .flag("--no-expect")
        .flag("--expect")
        .value("--check")
        .flag("--direct")
        .flag("--no-direct")
        .value("--rewrite")
        .value("--path")
        .value("--approvals")
        .value("--approvers")
        .value("--owner")
        .value("--keep-approvals")
        .flag("--remove");
    let a = parse(&spec, args)?;
    let h = here(ctx)?;
    let repo = &h.repo;
    let pol = repo.policy();
    let pattern = match a.pos.first() {
        None => {
            for (p, r) in &pol.protect {
                let rule = pol.rule_for(p);
                let checks = r.check.join(",");
                match rule {
                    Some(x) => {
                        if crate::model::ref_namespace(p) {
                            let from =
                                x.approvers.iter().map(|key| crate::access::show_principal(key)).collect::<Vec<_>>().join(",");
                            outln!(
                                ctx,
                                "{p}\tupdate {}\texpect {}\tcheck {}\tapprovals {} from {}",
                                x.update.name(),
                                x.expect,
                                if checks.is_empty() { "-" } else { &checks },
                                x.approvals,
                                if from.is_empty() { "maintainers" } else { &from }
                            );
                            continue;
                        }
                        let paths: Vec<String> = x.paths.iter().map(|(p, r)| format!("{p}={}", r.name())).collect();
                        outln!(
                            ctx,
                            "{p}\tupdate {}\texpect {}\tcheck {}\tdirect {}\trewrite {}{}{}",
                            x.update.name(),
                            x.expect,
                            if checks.is_empty() { "-".into() } else { checks },
                            x.direct,
                            x.rewrite.name(),
                            if paths.is_empty() { String::new() } else { format!("\tpaths {}", paths.join(",")) }
                                + &x.owners
                                    .iter()
                                    .map(|(p, who)| {
                                        let who: Vec<String> = who.iter().map(|k| crate::access::show_principal(k)).collect();
                                        format!("\towner {p}={}", who.join(","))
                                    })
                                    .collect::<String>()
                                + &if x.keep_approvals.is_empty() {
                                    String::new()
                                } else {
                                    format!("\tkeep-approvals {}", x.keep_approvals.join(","))
                                },
                            if x.approvals == 0 {
                                String::new()
                            } else {
                                let from: Vec<String> = x.approvers.iter().map(|k| crate::access::show_principal(k)).collect();
                                format!(
                                    "\tapprovals {} from {}",
                                    x.approvals,
                                    if from.is_empty() { "maintainers".to_string() } else { from.join(",") }
                                )
                            }
                        )
                    }
                    None => outln!(ctx, "{p}"),
                }
            }
            return Ok(0);
        }
        Some(p) => p.clone(),
    };
    if crate::model::ref_namespace(&pattern)
        && ["--direct", "--no-direct", "--rewrite", "--path", "--owner", "--keep-approvals"].iter().any(|flag| a.has(flag))
    {
        bail!("ref protection does not accept --direct, --no-direct, --rewrite, --path, --owner or --keep-approvals");
    }
    repo.require(ctx, "access")?;
    let _lock = repo.p.lock_maintenance()?;
    let mut all = repo.policy().protect;
    if a.has("--remove") {
        all.remove(&pattern);
    } else {
        let mut r: RuleSpec = all.get(&pattern).cloned().unwrap_or_default();
        let role = |s: &str| -> Result<String> {
            Role::parse(s).map(|r| r.name().to_string()).ok_or_else(|| exit(128, format!("fatal: unknown role '{s}'")))
        };
        if let Some(u) = a.get("--update") {
            r.update = Some(role(u)?);
        }
        if let Some(u) = a.get("--rewrite") {
            r.rewrite = Some(role(u)?);
        }
        if a.has("--no-expect") {
            r.expect = Some(false);
        }
        if a.has("--expect") {
            r.expect = Some(true);
        }
        if a.has("--direct") {
            r.direct = Some(true);
        }
        if a.has("--no-direct") {
            r.direct = Some(false);
        }
        if let Some(c) = a.get("--check") {
            r.check = c.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect();
        }
        if let Some(n) = a.get("--approvals") {
            r.approvals = Some(n.parse().map_err(|_| exit(128, format!("fatal: --approvals takes a number, not '{n}'")))?);
        }
        if let Some(who) = a.get("--approvers") {
            r.approvers = Vec::new();
            for w in who.split(',').filter(|x| !x.is_empty()) {
                r.approvers.push(
                    crate::access::parse_principal(w).ok_or_else(|| exit(128, format!("fatal: unknown user or group '{w}'")))?,
                );
            }
        }
        // `--path <path>=<role>` (repeatable); an empty role removes the path rule.
        for pr in a.all("--path") {
            let (path, rl) = pr.split_once('=').ok_or_else(|| exit(128, "usage: --path <path>=<role>"))?;
            fsutil::check_rel(path.trim_end_matches('/')).map_err(|_| exit(128, format!("fatal: bad path '{path}'")))?;
            if rl.is_empty() {
                r.paths.remove(path);
            } else {
                r.paths.insert(path.to_string(), role(rl)?);
            }
        }
        // `--owner <path>=<principal>[,<principal>]` (repeatable): a change of the path needs an approval by one of
        // them; an empty list removes the owners of the path.
        for owner in a.all("--owner") {
            let (path, who) =
                owner.split_once('=').ok_or_else(|| exit(128, "usage: --owner <path>=<principal>[,<principal>]"))?;
            fsutil::check_rel(path.trim_end_matches('/')).map_err(|_| exit(128, format!("fatal: bad path '{path}'")))?;
            let mut principals = Vec::new();
            for w in who.split(',').filter(|x| !x.is_empty()) {
                principals.push(
                    crate::access::parse_principal(w).ok_or_else(|| exit(128, format!("fatal: unknown user or group '{w}'")))?,
                );
            }
            if principals.is_empty() {
                r.owners.remove(path);
            } else {
                r.owners.insert(path.to_string(), principals);
            }
        }
        // `--keep-approvals <path>[,<path>]`: a newer version that changes only these paths keeps the approvals of the
        // earlier one; an empty value clears the list.
        if let Some(list) = a.get("--keep-approvals") {
            r.keep_approvals = Vec::new();
            for path in list.split(',').filter(|x| !x.is_empty()) {
                fsutil::check_rel(path.trim_end_matches('/')).map_err(|_| exit(128, format!("fatal: bad path '{path}'")))?;
                r.keep_approvals.push(path.to_string());
            }
        }
        all.insert(pattern, r);
    }
    set_config(&_lock, ctx, repo, "protect", serde_json::to_value(all)?)?;
    Ok(0)
}

/// Why a cache path is no cache (`save --overlays`, `overlay list`, `overlay repair`): its folder holds
/// files of the head state, and a cache would hide them from the states that follow.
pub(crate) const VERSIONED: &str = "not a cache: has versioned files; remove them from history first";
/// A folder with versioned files that an older layr made a cache, after it became plain again.
pub(crate) const VERSIONED_AGAIN: &str = "not a cache: has versioned files; a plain folder again";

/// Hidden helpers for tests: `layr debug changes <a> <b>` prints the raw change list.
pub fn debug(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let h = here(ctx)?;
    match args.first().map(|s| s.as_str()) {
        Some("changes") if args.len() >= 3 => {
            let a = h.repo.state_src(&revs::resolve_state(&h.repo, h.line.as_ref(), &args[1])?)?;
            let b = h.repo.state_src(&revs::resolve_state(&h.repo, h.line.as_ref(), &args[2])?)?;
            for c in changes::candidates(&a, &b)? {
                let k = |m: Option<&fsutil::Meta>| m.map(|x| format!("{:?}", x.ftype)).unwrap_or("-".into());
                outln!(
                    ctx,
                    "{}\t{}\t{}\t{}\t{:?}",
                    c.old_path().cloned().unwrap_or_default(),
                    c.path(),
                    k(c.old()),
                    k(c.new()),
                    c.data()
                );
            }
            Ok(0)
        }
        // A checked receive of a stream from stdin into the project's states (for tests of
        // the checks in `recv`): root only.
        Some("receive") if args.len() >= 3 => {
            if !ctx.caller.is_root() {
                return Err(exit(1, "error: debug receive needs root"));
            }
            let p = &h.repo.p;
            let parent = |u: &str| -> Option<std::path::PathBuf> {
                let id = p.db.state_by_subvol(u).ok().flatten()?;
                let path = p.state_path(&id);
                path.exists().then_some(path)
            };
            let e = crate::recv::Expect { name: &args[1], uuid: &args[2], parent: &parent, clones: &[] };
            crate::recv::receive(&mut std::io::stdin(), &p.states_dir(), &e)?;
            outln!(ctx, "received {}", args[1]);
            Ok(0)
        }
        _ => Err(exit(128, "usage: layr debug changes <a> <b> | layr debug receive <name> <uuid> < stream")),
    }
}

/// A keep name: printable, without whitespace, at most 255 bytes (a tool's own refs fit).
fn valid_keep_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 255 || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(exit(2, format!("error: invalid keep name '{name}': 1 to 255 bytes, no spaces or control characters")));
    }
    Ok(())
}

/// `layr keep list [--json]`, `layr keep drop <name>... | --all`: the local keeps of the current
/// line (`save --keep`). A keep holds one state on this machine only; no record makes it, so it
/// never reaches a remote, `layr undo` never reverses it, and the line's delete releases it.
pub fn keep(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let (sub, rest) = match args.split_first() {
        Some((s, r)) if !s.starts_with('-') => (s.as_str(), r),
        _ => ("list", args),
    };
    let h = here(ctx)?;
    let repo = &h.repo;
    let line = h.line()?.clone();
    match sub {
        "list" => {
            let a = parse(&Spec::new().flag("--json"), rest)?;
            let keeps = repo.p.db.keeps(&line.id)?;
            if a.has("--json") {
                let v: Vec<_> = keeps.iter().map(|(name, state)| serde_json::json!({"name": name, "state": state})).collect();
                outln!(ctx, "{}", serde_json::Value::Array(v));
            } else {
                for (name, state) in &keeps {
                    outln!(ctx, "{} {name}", ids::display(state));
                }
            }
            Ok(0)
        }
        "drop" => {
            let a = parse(&Spec::new().flag("--all").flag("-q|--quiet"), rest)?;
            repo.authorize_line(ctx, &line, crate::repo::LineOp::Save)?;
            let names: Vec<String> =
                if a.has("--all") { repo.p.db.keeps(&line.id)?.into_iter().map(|(n, _)| n).collect() } else { a.pos.clone() };
            if names.is_empty() && !a.has("--all") {
                return Err(exit(2, "usage: layr keep drop <name>... | --all"));
            }
            let _lock = repo.p.lock_maintenance()?;
            let mut missing = Vec::new();
            for name in &names {
                if !repo.p.lock_or_borrow()?.write(|tx| tx.keep_drop(&line.id, name))? {
                    missing.push(name.as_str());
                }
            }
            if !missing.is_empty() && !a.has("-q") {
                eprintln!("layr: no keep {}", missing.join(", "));
            }
            Ok(if missing.is_empty() { 0 } else { 1 })
        }
        _ => Err(exit(2, "usage: layr keep [list [--json] | drop <name>... | drop --all]")),
    }
}

#[cfg(test)]
mod op_log_tests {
    use super::*;
    use crate::ctx::Caller;
    use crate::model::Record;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn op_log_limits_decoding_in_the_actual_command() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("layr-op-log-{}", ids::new_id()));
        std::fs::create_dir_all(&dir)?;
        let store = crate::store::Store::open(&dir.join("store"))?;
        let project_dir = store.project_dir("p")?;
        std::fs::create_dir_all(project_dir.join("meta/db"))?;
        std::fs::create_dir_all(project_dir.join("lines/main"))?;
        std::fs::write(project_dir.join("lines/main/fixture"), "op log fixture\n")?;
        let db = crate::db::Db::open(&crate::store::db_file(&project_dir))?;
        let uid = std::fs::metadata(&dir)?.uid();
        let mut project = Record::untrusted_preview("project");
        project.id = ids::new_id();
        project.machine = store.machine.id.clone();
        project.data = serde_json::json!({"id": ids::new_id()});
        db.test_insert_record(&project, &serde_json::json!({"r": project, "s": ""}).to_string())?;
        db.test_connection().execute(
            "INSERT INTO lines(id,name,owner,machine,head,time) VALUES('wanted','main',?1,?2,'',0)",
            rusqlite::params![uid, store.machine.id],
        )?;
        for i in 1..=41 {
            let mut rec = Record::untrusted_preview("save");
            rec.id = ids::new_id();
            rec.machine = store.machine.id.clone();
            rec.seq = i;
            rec.time = i as i64;
            rec.data = serde_json::json!({"line": "wanted"});
            let mut raw = serde_json::json!({"r": rec, "s": ""});
            if i == 1 {
                raw["r"]["actor"] = serde_json::Value::Null;
            }
            db.test_insert_record(&rec, &raw.to_string())?;
        }
        let output = dir.join("output");
        let mut ctx = Ctx {
            store,
            caller: Caller::from_uid(uid),
            cwd: project_dir.join("lines/main"),
            env: std::collections::HashMap::new(),
            author: Default::default(),
            captures: Default::default(),
            out: std::cell::RefCell::new(Box::new(std::fs::File::create(&output)?)),
        };
        for all in [false, true] {
            for (limit, count) in [("1", 1), ("0", 1), ("30", 30)] {
                *ctx.out.borrow_mut() = Box::new(std::fs::File::create(&output)?);
                let mut args: Vec<String> = ["log", "--json", "-n", limit].into_iter().map(String::from).collect();
                if all {
                    args.push("--all".into());
                }
                assert_eq!(op(&ctx, &args)?, 0);
                let text = std::fs::read_to_string(&output)?;
                assert_eq!(text.lines().count(), count);
                let first: Record = serde_json::from_str(text.lines().next().unwrap())?;
                assert_eq!(first.seq, 41);
            }
        }
        // Outside a line, an omitted --all still reads the project log.
        ctx.cwd = project_dir;
        assert_eq!(op(&ctx, &["log".into(), "-n".into(), "1".into()])?, 0);
        assert!(op(&ctx, &["log".into(), "-n".into(), "100".into()]).is_err());
        drop(ctx);
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}

#[cfg(test)]
mod caller_import_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[test]
    fn batches_preserve_hard_links_symlinks_modes_and_times() -> Result<()> {
        let root = std::env::temp_dir().join(format!("layr-caller-import-{}", ids::new_id()));
        std::fs::create_dir_all(&root)?;
        let result = (|| -> Result<()> {
            let src = root.join("source");
            let dst = root.join("destination");
            std::fs::create_dir_all(src.join("sub"))?;
            std::fs::create_dir(&dst)?;
            for i in 0..130 {
                std::fs::write(src.join(format!("{i:03}")), format!("file {i}"))?;
            }
            std::fs::write(src.join("sub/private"), b"private")?;
            std::fs::set_permissions(src.join("sub/private"), std::fs::Permissions::from_mode(0o600))?;
            fsutil::set_mtime(&std::fs::File::open(src.join("000"))?, 1_000_000_000, 5)?;
            std::fs::hard_link(src.join("000"), src.join("last-alias"))?;
            std::os::unix::fs::symlink("sub/private", src.join("link"))?;
            std::fs::create_dir(src.join(".git"))?;
            std::fs::write(src.join(".git/config"), b"excluded")?;
            let ctx = Ctx {
                store: crate::store::Store::open(&root.join("store"))?,
                caller: crate::ctx::Caller::from_uid(rustix::process::geteuid().as_raw()),
                cwd: src.clone(),
                env: Default::default(),
                author: Default::default(),
                captures: Default::default(),
                out: std::cell::RefCell::new(Box::new(std::io::sink())),
            };
            assert_eq!(copy_folder(&ctx, &src, &dst, true, None)?, 133);
            for i in 0..130 {
                assert_eq!(std::fs::read_to_string(dst.join(format!("{i:03}")))?, format!("file {i}"));
            }
            assert_eq!(std::fs::metadata(dst.join("000"))?.ino(), std::fs::metadata(dst.join("last-alias"))?.ino());
            assert_eq!(std::fs::read_link(dst.join("link"))?, std::path::Path::new("sub/private"));
            assert_eq!(std::fs::read(dst.join("sub/private"))?, b"private");
            assert_eq!(std::fs::metadata(dst.join("sub/private"))?.mode() & 0o777, 0o600);
            let metadata = std::fs::metadata(dst.join("000"))?;
            assert_eq!((metadata.mtime(), metadata.mtime_nsec()), (1_000_000_000, 5));
            assert!(!dst.join(".git").exists());
            Ok(())
        })();
        std::fs::remove_dir_all(&root)?;
        result
    }
}
