//! Read-only diagnostics for a line's regenerable output and the tools that build it.

use crate::{ctx::Ctx, ignore_rules::Rules, privs};
use anyhow::Result;
use layr_adapter::{Finding, Host};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

struct DoctorHost<'a> {
    ctx: &'a Ctx,
    until: Instant,
}

impl Host for DoctorHost<'_> {
    fn command(&self, program: &str) -> std::io::Result<Command> {
        use std::os::unix::process::CommandExt;
        if self.ctx.caller.is_root() || (rustix::process::getuid().is_root() && !rustix::process::geteuid().is_root()) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let mut command = Command::new(program);
        let mut path = crate::cache_hook::owner_path_defaults(&self.ctx.caller.home);
        if let Some(caller) = self.ctx.env("PATH") {
            path = format!("{caller}:{path}");
        }
        privs::command_as_caller(&mut command, self.ctx, &[("PATH".into(), path)]).map_err(std::io::Error::other)?;
        command.process_group(0);
        Ok(command)
    }

    fn deadline(&self) -> Instant {
        self.until
    }

    fn env(&self, name: &str) -> Option<String> {
        if name == "HOME" {
            Some(self.ctx.caller.home.to_string_lossy().into_owned())
        } else {
            self.ctx.env.get(name).cloned()
        }
    }

    fn env_names(&self) -> Vec<String> {
        self.ctx.env.keys().cloned().collect()
    }
    fn read_filesystem(&self, read: &mut dyn FnMut()) -> std::io::Result<()> {
        privs::as_caller_fs(self.ctx, || {
            read();
            Ok(())
        })
        .map_err(std::io::Error::other)
    }
}

pub fn run(ctx: &Ctx, args: &[String]) -> Result<i32> {
    let json = match args {
        [] => false,
        [arg] if arg == "--json" => true,
        _ => return Err(super::exit(2, "usage: layr doctor [--json]")),
    };
    let here = super::here_with_git_follow(ctx, false)?;
    let root = here.repo.working(here.line()?);
    let lines = here.repo.p.lines_dir();
    let overlays: BTreeMap<_, _> = here.repo.folder_overlays()?.into_iter().map(|(name, folder)| (folder, name)).collect();
    let settings =
        overlays.values().map(|name| Ok((name, here.repo.overlay_props(name)?.prune))).collect::<Result<BTreeMap<_, _>>>()?;
    let configured = here.repo.p.config_strings("regenerable");

    let mut findings = Vec::new();
    if let Ok(filesystem) = crate::sys::fs_type_name(&lines) {
        match filesystem.as_str() {
            "apfs" | "btrfs" => {}
            "ext4" | "tmpfs" => findings.push(Finding::new(
                "core.no-reflink",
                true,
                format!("The line volume at {} uses {filesystem} and cannot reflink output", lines.display()),
            )),
            _ => findings.push(Finding::new(
                "core.reflink-unknown",
                false,
                format!("Reflinks could not be confirmed for the line volume at {} ({filesystem})", lines.display()),
            )),
        }
    }
    let host = DoctorHost { ctx, until: Instant::now() + crate::cache_hook::HOOK_LIMIT };
    let (projects, declared) = privs::as_caller_fs(ctx, || {
        let declared: BTreeSet<_> = configured
            .into_iter()
            .chain(overlays.keys().cloned())
            .chain(crate::repo::declared_regenerable(&root, false)?)
            .collect();
        let ignored = Rules::new(&root);
        let mut projects: BTreeMap<_, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut paths = Vec::new();
        for folder in declared {
            let path = crate::fsutil::safe_join(&root, &folder)?;
            if !ignored.ignored(&folder, true) {
                findings.push(
                    Finding::new("core.cache-not-ignored", true, format!("Declared cache folder {folder} is not ignored"))
                        .with_fix(root.join(".gitignore").display().to_string(), format!("/{folder}/")),
                );
            }
            let setting = overlays.get(&folder).and_then(|name| settings[name].as_deref());
            if let (Some(adapter), Some(project)) = (crate::cache_hook::adapter_for(setting, &path), path.parent()) {
                projects.entry(adapter.spec().name).or_default().insert(project.to_path_buf());
            }
            paths.push(path);
        }
        Ok((projects, paths))
    })?;

    // Keep tool execution outside the caller filesystem scope. On Darwin the scope only
    // changes effective IDs, while command_as_caller performs a permanent drop in the child.
    let lines_fs = crate::fs::filesystem_id(&lines).ok();
    let declared: Vec<_> = declared.iter().map(PathBuf::as_path).collect();
    let mut projects = projects;
    let mut seen = BTreeSet::new();
    for adapter in crate::cache_hook::registered() {
        let name = adapter.spec().name;
        let mut roots = projects.remove(name).unwrap_or_default();
        roots.insert(root.clone());
        for project in roots {
            let inspection = adapter.inspect(&host, &project, &declared);
            findings.extend(inspection.findings);
            let (Some(lines_fs), Some(store)) = (&lines_fs, inspection.store) else { continue };
            if !seen.insert((name, store.path.clone())) {
                continue;
            }
            let foreign = privs::as_caller_fs(ctx, || {
                let existing = store.path.ancestors().find(|path| path.is_dir());
                Ok(existing.and_then(|path| crate::fs::filesystem_id(path).ok()).is_some_and(|found| !lines_fs.same_as(&found)))
            })?;
            if foreign {
                findings.push(Finding::new(
                    "core.tool-store-device",
                    true,
                    format!(
                        "{} store at {} is on another filesystem than the lines. Set {} to a path on the line volume.",
                        name,
                        store.path.display(),
                        store.setting
                    ),
                ));
            }
        }
    }

    // Past decisions of this line that the caller may see (the project, and the overlay that held the folder then).
    let id = layr_types::LineId::parse(&here.line()?.id).ok();
    // The overlay must still be the one of the decision (a removed overlay's successor has another root). Its identity
    // is checked after its policy: a policy read from a successor fails this check, as roots never come back.
    let reads = |e: &crate::cache_journal::Entry| {
        e.overlay.as_ref().is_some_and(|name| {
            here.repo.reads_overlay(name, ctx.caller.uid, ctx.caller.gid).unwrap_or(false)
                && here.repo.need_overlay(name).is_ok_and(|info| Some(info.root) == e.overlay_root)
        })
    };
    // A past decision is information (`warn: false`); its id is its reason code.
    match crate::cache_journal::read(&here.repo.p.meta_dir()) {
        _ if here.repo.can_read(ctx).is_err() => {}
        Ok(all) => findings.extend(
            all.into_iter()
                .rev()
                // The current line's decisions, and those about the cache storage of the overlays it may read.
                .filter(|e| e.line.is_none_or(|line| Some(line) == id) && reads(e))
                .map(|e| Finding::new(e.cause.map_or("core.history", |c| c.code()), false, e.text())),
        ),
        // Not the parse error itself: it can quote a row of a line or view the caller may not see.
        Err(_) => findings.push(Finding::new("core.history-unreadable", true, "The cache decision journal cannot be read")),
    }

    if json {
        let values: Vec<_> = findings
            .iter()
            .map(|finding| {
                serde_json::json!({
                    "id": finding.id,
                    "warn": finding.warn,
                    "text": finding.text,
                    "fix": finding.fix.as_ref().map(|(file, lines)| serde_json::json!({ "file": file, "lines": lines })),
                })
            })
            .collect();
        outln!(ctx, "{}", serde_json::to_string(&values)?);
    } else {
        if findings.is_empty() {
            outln!(ctx, "ok: no cache findings");
        }
        for finding in &findings {
            outln!(ctx, "{}: {}", if finding.warn { "warn" } else { "ok" }, finding.text);
            if let Some((file, lines)) = &finding.fix {
                outln!(ctx, "  {}\n  {}", file, lines.replace('\n', "\n  "));
            }
        }
    }
    Ok(i32::from(findings.iter().any(|finding| finding.warn)))
}
