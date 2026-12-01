//! Command entry points for virtual line views.

use crate::changes;
use crate::cmd::{exit, here, Here};
use crate::ctx::Ctx;
use crate::fsutil;
use crate::ids;
use crate::model::{Line, StateKind};
use crate::repo::Repo;
use crate::views::*;
use anyhow::{bail, Result};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;

/// `layr save -m <message>` of a virtual line: every change of the view becomes the new head.
pub fn save(ctx: &Ctx, h: &Here, line: &Line, v: &View, message: &str, quiet: bool, json: bool) -> Result<i32> {
    let repo = &h.repo;
    repo.authorize_line(ctx, line, crate::repo::LineOp::Direct)?;
    let _line_lock = repo.line_lock(line)?;
    let line = repo.line(&line.id)?;
    let t = trees(repo, &line, v)?;
    let list = file_changes(&t, v)?;
    if list.is_empty() {
        if json {
            outln!(ctx, "{}", crate::cmd::work::nothing_json(&line));
        } else {
            outln!(ctx, "On line {}\nnothing to save, working tree clean", line.name);
        }
        return Ok(1);
    }
    let head = repo.state(&line.head)?;
    let mut st = write_state(ctx, repo, &line, &t, &list, StateKind::Commit, message)?;
    let checked = crate::cmd::work::named_checks(
        ctx,
        repo,
        &head,
        &mut st,
        &t.head.clone().into(),
        &t.merged.clone().into(),
        &line,
        &list,
        Default::default(),
    );
    if let Err(error) = checked {
        repo.discard_states(std::slice::from_ref(&st));
        return Err(error);
    }
    let moved = repo.commit_line(&_line_lock, &line, &line.head, |locked, now| {
        repo.move_head(locked, ctx, "commit", now, &st.id, vec![st.clone()], None, serde_json::json!({"line": line.id}))
    });
    if let Err(e) = moved {
        if matches!(e, crate::db::CommitResolution::NotCommitted(_)) {
            repo.discard_states(std::slice::from_ref(&st));
        }
        return Err(e.into());
    }
    if json {
        let new_root = repo.state_src(&st.id)?;
        let fds = crate::diff::file_diffs(&t.head, &new_root, &changes::with_renames(&t.head, &new_root, list))?;
        let mut out = crate::cmd::work::saved_json(&line, &st, &fds);
        // A virtual line saves every change: nothing is left out.
        out["left_out"] = serde_json::json!({"untracked": [], "modified": []});
        out["amend"] = serde_json::json!(false);
        outln!(ctx, "{out}");
    } else if !quiet {
        outln!(ctx, "[{} {}] {}", line.name, ids::short(&st.id), message.lines().next().unwrap_or(""));
        let new_root = repo.state_src(&st.id)?;
        for c in changes::with_renames(&t.head, &new_root, list) {
            let code = match (c.old(), c.new(), c.old_path()) {
                (_, _, Some(o)) => format!("rename {o} =>"),
                (None, _, _) => "create".into(),
                (_, None, _) => "delete".into(),
                _ => "modify".into(),
            };
            outln!(ctx, " {code} {}", c.path());
        }
    }
    Ok(0)
}

/// Delete a virtual line through the same owned final-save protocol as a folder line.
pub fn delete(
    ctx: &Ctx,
    repo: &Repo,
    line_lock: crate::store::LineLeaseSet,
    target: &crate::lineops::DeleteTarget,
    discard: bool,
    check: impl Fn(&Line) -> Result<()>,
) -> Result<()> {
    // The caller holds lifecycle -> line, including the deletion's initial safety checks.
    let l = target.validate(repo)?;
    let at = repo.working(&l);
    // Unmount first: a write after the read of the final state would be lost. The upper folder
    // holds the changes without the mount. The mark keeps other processes (a fast line mounts
    // again on use) from mounting it meanwhile; a failure before the record mounts it again.
    hold_unmounted(&l);
    mark_unmounting(&repo.p, &l.id)?;
    let was_mounted = is_mounted(&at);
    let remount = || {
        unmark_unmounting(&repo.p, &l.id);
        if was_mounted && !is_mounted(&at) {
            if let Err(e) = mount(&dir(&repo.p, &l.id), &at) {
                eprintln!("warning: cannot mount the line {} again: {e:#}", l.name);
            }
        }
    };
    let prepared = (|| {
        // Validate the mounted identity before our own unmount changes it. The caller's
        // lifecycle and line leases exclude management changes while we capture the
        // exposed mountpoint; that identity then protects the preparation gap.
        let unmounted_target = if was_mounted {
            unmount(&at)?;
            Some(crate::lineops::DeleteTarget::capture(repo, &l)?)
        } else {
            None
        };
        let target = unmounted_target.as_ref().unwrap_or(target);
        crate::cmd::branch::prepare_deletion(ctx, repo, &l, line_lock, upper(&repo.p, &l.id).exists(), discard, || {
            let fresh = target.validate(repo)?;
            repo.authorize_line(ctx, &fresh, crate::repo::LineOp::Manage)?;
            check(&fresh)?;
            Ok(fresh)
        })
    })();
    let (_lock, fresh, last, staged) = match prepared {
        Ok(p) => p,
        Err(e) => {
            remount();
            return Err(e);
        }
    };
    if let Err(e) = crate::cmd::branch::delete_recorded(&_lock, ctx, repo, &fresh, last, at.exists(), staged) {
        remount();
        return Err(e);
    }
    crate::fast_cache::remove(&repo.p, &fresh.id)?;
    repo.p.trash(&dir(&repo.p, &fresh.id))?;
    drop(_lock);
    if let Err(e) = repo.finish_line_delete_caches(ctx) {
        eprintln!("warning: cache overlay lines of deleted lines stay until the next gc: {e:#}");
    }
    Ok(())
}

pub fn show(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let spec = crate::args::Spec::new().flag("--folder").flag("--none").flag("--virtual");
    let a = crate::args::parse(&spec, args)?;
    let modes = ["--folder", "--none", "--virtual"].iter().filter(|m| a.has(m)).count();
    if a.pos.is_empty() || a.pos.len() > 2 || modes != 1 || (a.pos.len() == 2 && !a.has("--folder")) {
        return Err(exit(2, "usage: layr line show <line> --folder [<path>] | --none | --virtual"));
    }
    let h = here(ctx)?;
    let repo = &h.repo;
    let l = repo.line(&a.pos[0])?;
    repo.authorize_line(ctx, &l, crate::repo::LineOp::Manage)?;
    let Some(mut v) = of_line(&repo.p, &l.id) else {
        return Err(exit(1, format!("line {} has a folder; only virtual lines change their view for now", l.name)));
    };
    // Fast lines are not experimental.
    if !v.fast {
        require_enabled(ctx)?;
    }
    if h.line.as_ref().is_some_and(|c| c.id == l.id) || ctx.cwd.starts_with(repo.working(&l)) {
        return Err(exit(1, "run this command outside the line's folder: its mount changes"));
    }
    let _lifecycle = lifecycle_lock(repo, &l)?;
    let _line_lock = repo.line_lock(&l)?;
    let l = repo.line(&l.id)?;
    let at = repo.working(&l);
    if a.has("--none") {
        if is_mounted(&at) {
            unmount(&at)?;
        }
        let _ = std::fs::remove_dir(&at);
        v.mounted = false;
        write_view(&repo.p, &v)?;
        outln!(ctx, "Line {} has no folder now; its changes stay in {}", l.name, upper(&repo.p, &l.id).display());
        return Ok(0);
    }
    if a.has("--virtual") {
        if !is_mounted(&at) {
            if at.symlink_metadata().is_err() {
                std::fs::create_dir(&at)?;
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o700))?;
            }
            mount(&dir(&repo.p, &l.id), &at)?;
        }
        v.mounted = true;
        write_view(&repo.p, &v)?;
        outln!(ctx, "Line {} is virtual at {}", l.name, at.display());
        return Ok(0);
    }
    // --folder: a native folder with the merged content, then the view goes.
    let target = match a.pos.get(1) {
        Some(p) => {
            let p = ctx.cwd.join(p);
            if p.symlink_metadata().is_ok() {
                bail!("{} already exists", p.display());
            }
            Some(p)
        }
        None => None,
    };
    let t = trees(repo, &l, &v)?;
    strip_quarantine(&t.upper, &{
        let mut all = BTreeSet::new();
        fsutil::walk(t.upper.as_path(), "", &mut |rel, _| {
            all.insert(rel.to_string());
            Ok(true)
        })?;
        all
    });
    let tmp = repo.p.work_dir().join(crate::store::temp_name());
    std::fs::create_dir_all(repo.p.work_dir())?;
    let mut moved_caches: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    let made = (|| -> Result<()> {
        t.merged.materialize(&tmp, false)?;
        for name in SYSTEM_ROOT_NAMES {
            let p = tmp.join(name);
            if p.symlink_metadata().is_ok() {
                crate::fs::remove(&p)?;
            }
        }
        if v.fast {
            restore_fast_caches(repo, &l, &t.upper, &tmp, &mut moved_caches)?;
        }
        repo.prepare_at(&l, &l.head, &tmp, &[])?;
        repo.validate_cache_locations(&l, &tmp, target.as_deref().unwrap_or(&at), crate::cache_overlay::CacheAccess::Prepared)
    })();
    if let Err(e) = made {
        for (from, to) in moved_caches.into_iter().rev() {
            let _ = std::fs::rename(to, from);
        }
        let _ = crate::fs::remove(&tmp);
        return Err(e);
    }
    if is_mounted(&at) {
        if let Err(e) = unmount(&at) {
            for (from, to) in moved_caches.into_iter().rev() {
                let _ = std::fs::rename(to, from);
            }
            let _ = crate::fs::remove(&tmp);
            return Err(e);
        }
    }
    let _ = std::fs::remove_dir(&at);
    let dst = target.clone().unwrap_or_else(|| at.clone());
    crate::fsutil::rename_tree(&tmp, &dst)?;
    if let Some(p) = &target {
        let _lock = _line_lock.lock(&repo.p)?;
        repo.p.set_moved_path(&l.id, Some(p))?;
    }
    if v.fast {
        crate::fast_cache::remove(&repo.p, &l.id)?;
    }
    repo.p.trash(&dir(&repo.p, &l.id))?;
    outln!(ctx, "Line {} has a folder at {}", l.name, dst.display());
    Ok(0)
}

/// Replaces a fast line's cache and `.git` symlinks in `tmp` with the real cache folders from
/// `lines/.caches/<line id>` so `layr line show <line> --folder` produces a self-contained classic
/// folder with warm caches.
pub(crate) fn restore_fast_caches(
    repo: &Repo,
    line: &Line,
    upper: &std::path::Path,
    tmp: &std::path::Path,
    moved: &mut Vec<(std::path::PathBuf, std::path::PathBuf)>,
) -> Result<()> {
    let croot = crate::fast_cache::root(&repo.p, &line.id);
    for (rel, link_target) in crate::views::cache_links_in(upper)? {
        let dst = fsutil::safe_join(tmp, &rel)?;
        if dst.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
            std::fs::remove_file(&dst)?;
        }
        if rel == ".git" {
            continue;
        }
        if crate::fast_cache::is_cache_target(&link_target, &croot)
            && link_target.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            fsutil::make_parents(tmp, &rel, None)?;
            std::fs::rename(&link_target, &dst)?;
            moved.push((link_target, dst));
        }
    }
    Ok(())
}
