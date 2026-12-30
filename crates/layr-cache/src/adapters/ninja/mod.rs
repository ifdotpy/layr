//! Ninja / GN / Siso build-graph relocation adapter.

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::{fs, path::Path, process::Command};

use super::{
    C_DRIVERS, CACHE_META_FILE, CLANG_REVISION, CacheAdapter, MtimeUnavailable, RUST_REVISION, RelocateContext, RelocateReport,
    checkout_revisions, clamp_baseline_mtime, executable_path, normalize_prefix, workspace_binary_at, workspace_version,
};
use crate::cache_common::dep_matches_unbumpable;

mod log;
pub(crate) use log::bound_by_ninja_log;
use log::verify_ninja_deps;

/// reports `baseline_mtime` for `LayrFS` deterministic `mtime` (ADR-0005, ADR-0006).
#[derive(Clone, Copy, Debug, Default)]
pub struct NinjaAdapter;

#[cfg(test)]
mod ninja_tests;

impl CacheAdapter for NinjaAdapter {
    fn uses_mtime(&self) -> bool {
        true
    }
    fn in_workspace(&self) -> bool {
        true
    }

    fn checkout_identity(&self, _: &str, root: &Path) -> Option<String> {
        checkout_revisions(root, &[CLANG_REVISION, RUST_REVISION])
    }

    fn identity(&self, name: &str, root: &Path) -> Option<String> {
        let name = &*name.to_ascii_lowercase();
        let probe = || {
            let (revisions, search) = (self.checkout_identity(name, root)?, std::env::var("PATH").ok()?);
            // A graph can mix drivers (clang + clang++, cc + c++), so hash every present driver.
            let drivers = C_DRIVERS
                .par_iter()
                .filter_map(|&bin| {
                    executable_path(bin, &search, root).map(|p| workspace_binary_at(bin, root, &p).map(|id| (bin, id)))
                })
                .collect::<Option<Vec<_>>>()?;
            if drivers.is_empty() && !root.join(CLANG_REVISION).is_file() {
                return None;
            }
            let compiler = blake3::hash(&serde_json::to_vec(&drivers).ok()?);
            let builder = match name {
                "siso" => workspace_version("siso", root)?,
                "gn" => workspace_version("gn", root).unwrap_or_default(),
                _ => workspace_version("ninja", root).unwrap_or_default(),
            };
            Some(format!("{name}:{compiler}:{revisions}:{builder}"))
        };
        Some(probe().unwrap_or_else(|| super::unknown_toolchain(name)))
    }

    fn name(&self) -> &'static str {
        "ninja"
    }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        // Sources go no later than the oldest output second, so no output, log or manifest moves.
        let mut rep = RelocateReport { baseline_mtime: Some(clamp_baseline_mtime(ctx.baseline_mtime)), ..Default::default() };
        run_verify(ctx, &mut rep, &[])?;
        if rep.checked_files == 0 && fs::read_dir(&ctx.cache_dir)?.any(|e| e.is_ok_and(|e| e.file_name() != CACHE_META_FILE)) {
            bail!("unsupported_format: no build graph in {}", ctx.cache_rel_path);
        }
        Ok(rep)
    }

    fn verify_unbumpable(&self, ctx: &RelocateContext, unbumpable: &[String], _bumped_links: &[String]) -> Result<Vec<String>> {
        if unbumpable.is_empty() {
            return Ok(Vec::new());
        }
        let mut rep = RelocateReport::default();
        run_verify(ctx, &mut rep, unbumpable)?;
        if rep.checked_files == 0 {
            bail!(MtimeUnavailable(format!("cannot verify unbumpable input '{}' without ninja graph", unbumpable[0])));
        }
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct NinjaScan {
    visited: std::collections::HashSet<(std::path::PathBuf, bool)>,
    extra_deps: Vec<String>,
    outside_out: bool,
    legacy_secs: std::collections::HashMap<u64, u32>,
}

fn has_non_out_var(s: &str) -> bool {
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        let r = &rest[i + 1..];
        let skip = if r.starts_with("{out}") {
            5
        } else if r
            .strip_prefix("out")
            .is_some_and(|a| !a.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'))
        {
            3
        } else if r.starts_with(['$', ' ', ':']) {
            1
        } else {
            return true;
        };
        rest = &r[skip..];
    }
    false
}

fn run_verify(ctx: &RelocateContext, rep: &mut RelocateReport, unbumpable: &[String]) -> Result<()> {
    let old = ctx.old_root.as_deref();
    let mut scan = NinjaScan::default();
    verify_graph(&ctx.cache_dir, old, ctx, rep, unbumpable, &mut scan)?;
    let (old_prefix, new_prefix, base) =
        (old.map(normalize_prefix), normalize_prefix(&ctx.new_root), Some(ctx.cache_rel_path.trim_matches('/')));
    for df in std::mem::take(&mut scan.extra_deps) {
        if !df.contains('$') {
            let p = ctx.cache_dir.join(&df);
            if p.is_file() {
                verify_ninja_file_recursive(&p, ctx, old_prefix.as_deref(), &new_prefix, base, unbumpable, &mut scan, true)?;
            }
        } else if df.starts_with('/') || df.contains("..") || scan.outside_out || has_non_out_var(&df) {
            bail!(MtimeUnavailable(format!("cannot verify ninja depfile '{df}' for unbumpable input '{}'", unbumpable[0])));
        } else if df.ends_with(".d") {
            continue;
        } else if let Some((_, ext)) = df.rsplit_once('.')
            && !ext.is_empty()
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            let mut stack = vec![ctx.cache_dir.clone()];
            while let Some(d) = stack.pop() {
                for e in fs::read_dir(&d)?.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().and_then(|s| s.to_str()) == Some(ext) {
                        verify_ninja_file_recursive(
                            &p,
                            ctx,
                            old_prefix.as_deref(),
                            &new_prefix,
                            base,
                            unbumpable,
                            &mut scan,
                            true,
                        )?;
                    }
                }
            }
        } else {
            bail!(MtimeUnavailable(format!("cannot verify ninja depfile '{df}' for unbumpable input '{}'", unbumpable[0])));
        }
    }
    Ok(())
}

fn verify_graph(
    dir: &Path,
    old: Option<&Path>,
    ctx: &RelocateContext,
    report: &mut RelocateReport,
    unbumpable: &[String],
    scan: &mut NinjaScan,
) -> Result<()> {
    let (root, old_prefix, new_prefix) = (&ctx.new_root, old.map(normalize_prefix), normalize_prefix(&ctx.new_root));
    // Ninja resolves all build/subninja paths relative to the graph working directory, not nested files.
    let graph_base = ctx.cache_rel_path.trim_matches('/');
    let mut siso = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if dir == ctx.cache_dir && entry.file_name() == CACHE_META_FILE {
            continue;
        }
        let (path, kind, name) = (entry.path(), entry.file_type()?, entry.file_name().to_string_lossy().into_owned());
        if unbumpable.is_empty() && path.exists() {
            report.baseline_mtime = report.baseline_mtime.min(Some(super::output_secs(&path)?));
        }
        if unbumpable.is_empty() && name == ".ninja_log" {
            if !kind.is_file() {
                bail!("unsafe build metadata {}", path.display());
            }
            // Sources go no later than every time Ninja compares against them, including `.ninja_log` restat times.
            let mut f = report.baseline_mtime.map(|s| (s, 0));
            let legacy = ctx.origin.as_ref().is_none_or(|m| m.version < super::ORIGIN_VERSION);
            bound_by_ninja_log(&path, &mut f, legacy, legacy, &mut scan.legacy_secs)?;
            report.baseline_mtime = f.map(|s| s.0);
        }
        if kind.is_dir() {
            verify_graph(&path, old, ctx, report, unbumpable, scan)?;
            continue;
        }
        if name == ".siso_deps" && !dir.join(".siso_fs_state").is_file() {
            bail!("unsupported_format: Siso dependencies without filesystem state");
        }
        if name.ends_with(".ninja") || name.ends_with(".d") || matches!(&*name, "args.gn" | ".ninja_deps" | ".siso_fs_state") {
            if !kind.is_file() {
                bail!("unsafe build metadata {}", path.display());
            }
            match &*name {
                ".ninja_deps" => {
                    verify_ninja_deps(&path, root, old_prefix.as_deref(), &new_prefix, Some(graph_base), unbumpable)?
                }
                ".siso_fs_state" => {
                    if !unbumpable.is_empty() {
                        bail!(MtimeUnavailable(format!(
                            "cannot verify unbumpable input '{}' against siso fs state",
                            unbumpable[0]
                        )));
                    }
                    siso = true;
                }
                _ => verify_ninja_file_recursive(
                    &path,
                    ctx,
                    old_prefix.as_deref(),
                    &new_prefix,
                    Some(graph_base),
                    unbumpable,
                    scan,
                    name.ends_with(".d"),
                )?,
            }
            if name != "args.gn" {
                report.checked_files += 1;
            }
        }
    }
    if siso {
        let from = old.context("missing original Siso workspace")?;
        if from != root {
            let out = Command::new("siso")
                .current_dir(root)
                .args(["fs", "relocate", "-C"])
                .arg(dir)
                .arg("-from")
                .arg(from)
                .output()
                .context("siso fs relocate")?;
            if !out.status.success() {
                bail!("siso fs relocate: {}", String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("failed"));
            }
            report.rewritten_files += 1;
        }
    }
    Ok(())
}

fn tokenize_ninja(rest: &str, split_words: bool) -> Result<Vec<String>> {
    let (mut out, mut cur, mut chars) = (Vec::new(), String::new(), rest.chars());
    while let Some(ch) = chars.next() {
        if ch == '$' {
            match chars.next() {
                Some(e @ (' ' | ':' | '$')) => cur.push(e),
                Some(_) => bail!(MtimeUnavailable("cannot verify unbumpable input against unresolved ninja variable".into())),
                None => {}
            }
        } else if split_words && matches!(ch, ' ' | '|' | ':') {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

pub(super) fn check_ninja_dep(
    clean: &str,
    path: &Path,
    loc: Option<usize>,
    root: &Path,
    old_prefix: Option<&str>,
    new_prefix: &str,
    base_rel: Option<&str>,
    unbumpable: &[String],
) -> Result<()> {
    if is_foreign_abs_path(clean, old_prefix, new_prefix) {
        bail!("foreign absolute path '{clean}' in {}{}", path.display(), loc.map_or(String::new(), |l| format!(":{l}")));
    }
    if !unbumpable.is_empty()
        && let Some(u) = dep_matches_unbumpable(clean, root, new_prefix, old_prefix, base_rel, unbumpable, false)
    {
        bail!(MtimeUnavailable(format!("cannot mark changed input '{u}' newer than cached outputs")));
    }
    Ok(())
}

fn find_unescaped_ninja_colon(s: &str) -> Option<usize> {
    let (b, mut i) = (s.as_bytes(), 0);
    while i < b.len() {
        if b[i] == b'$' {
            i += 2;
        } else if b[i] == b':' {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

fn verify_ninja_file_recursive(
    path: &Path,
    ctx: &RelocateContext,
    old_prefix: Option<&str>,
    new_prefix: &str,
    base_rel: Option<&str>,
    unbumpable: &[String],
    scan: &mut NinjaScan,
    is_dep: bool,
) -> Result<()> {
    let key = (fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()), is_dep);
    if !scan.visited.insert(key) {
        return Ok(());
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.contains(&0) {
        bail!("corrupted ninja file (NUL byte) in {}", path.display());
    }
    let text =
        std::str::from_utf8(&bytes).with_context(|| format!("corrupted ninja file (invalid UTF-8) in {}", path.display()))?;
    let (mut cont, mut includes) = (String::new(), Vec::new());
    for (idx, raw_line) in text.lines().chain(std::iter::once("")).enumerate() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start_matches(' ');
        if cont.is_empty() && (trimmed.is_empty() || (!is_dep && trimmed.starts_with('#'))) {
            continue;
        }
        let ends_cont = if is_dep {
            trimmed.bytes().rev().take_while(|&b| b == b'\\').count() == 1
        } else {
            trimmed.bytes().rev().take_while(|&b| b == b'$').count() % 2 == 1
        };
        if ends_cont {
            cont.push_str(&trimmed[..trimmed.len() - 1]);
            let rule_end = cont.starts_with("build ")
                && find_unescaped_ninja_colon(&cont).is_some_and(|c| {
                    let r = cont[c + 1..].trim_matches(' ');
                    !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                });
            if is_dep {
                cont.push('\x0b');
            } else if rule_end || matches!(cont.as_str(), "build" | "include" | "subninja" | "default") {
                cont.push(' ');
            }
            continue;
        }
        let line = if cont.is_empty() {
            trimmed.to_owned()
        } else {
            cont.push_str(trimmed);
            std::mem::take(&mut cont)
        };
        if let Some(old) = old_prefix
            && !old.is_empty()
            && old != new_prefix
            && line.contains(old)
        {
            bail!("foreign absolute path '{old}' found in {}:{}", path.display(), idx + 1);
        }
        if is_dep {
            if let Some(colon) = crate::cache_common::find_ninja_rule_colon(&line) {
                let mut err = None;
                crate::cache_common::tokenize_makefile_prereqs(&line[colon + 1..], true, |tok| {
                    if err.is_none() {
                        err = check_ninja_dep(
                            &tok,
                            path,
                            Some(idx + 1),
                            &ctx.new_root,
                            old_prefix,
                            new_prefix,
                            base_rel,
                            unbumpable,
                        )
                        .err();
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
            }
        } else if !unbumpable.is_empty()
            && let Some(rhs) = line.strip_prefix("depfile").and_then(|r| r.trim_start_matches(' ').strip_prefix('='))
        {
            let rhs = rhs.trim_start_matches(' ');
            if !rhs.is_empty() && (!rhs.ends_with(".d") || rhs.starts_with('/') || rhs.contains("..") || rhs.contains('$')) {
                scan.extra_deps.push(rhs.to_owned());
            }
        } else if !unbumpable.is_empty()
            && let Some(rhs) = line.strip_prefix("dyndep").and_then(|r| r.trim_start_matches(' ').strip_prefix('='))
        {
            includes.extend(tokenize_ninja(rhs.trim_start_matches(' '), false)?);
        } else if ["build ", "include ", "subninja ", "default "].iter().any(|p| line.starts_with(p)) {
            let is_inc = line.starts_with("include ") || line.starts_with("subninja ");
            let rest = line.split_once(' ').map_or("", |(_, r)| r);
            if line.starts_with("build ")
                && let Some(c) = find_unescaped_ninja_colon(rest)
                && rest[..c].split(' ').any(|o| o.starts_with('/') || o.contains("..") || o.contains('$'))
            {
                scan.outside_out = true;
            }
            let words = if !unbumpable.is_empty() {
                tokenize_ninja(rest, true)?
            } else {
                rest.split(' ').filter(|s| !s.is_empty()).map(|s| s.trim_end_matches(':').to_owned()).collect()
            };
            for tok in words {
                check_ninja_dep(&tok, path, Some(idx + 1), &ctx.new_root, old_prefix, new_prefix, base_rel, unbumpable)?;
                if is_inc && !unbumpable.is_empty() {
                    includes.push(tok);
                }
            }
        }
    }
    for inc in includes {
        let inc_path = if Path::new(&inc).is_absolute() { std::path::PathBuf::from(&inc) } else { ctx.cache_dir.join(&inc) };
        if !inc_path.is_file() {
            bail!(MtimeUnavailable(format!("cannot verify ninja include '{inc}' for unbumpable input '{}'", unbumpable[0])));
        }
        verify_ninja_file_recursive(&inc_path, ctx, old_prefix, new_prefix, base_rel, unbumpable, scan, false)?;
    }
    Ok(())
}

fn is_foreign_abs_path(p: &str, old_prefix: Option<&str>, new_prefix: &str) -> bool {
    if !p.starts_with('/') {
        return false;
    }
    if old_prefix.is_some_and(|old| !old.is_empty() && old != new_prefix && p.starts_with(old)) {
        return true;
    }
    if !new_prefix.is_empty() && p.starts_with(new_prefix) {
        return false;
    }
    const SYS: &[&str] = &["/usr/", "/lib/", "/lib64/", "/Library/", "/System/", "/Applications/", "/opt/", "/nix/"];
    !SYS.iter().any(|s| p.starts_with(s))
}
