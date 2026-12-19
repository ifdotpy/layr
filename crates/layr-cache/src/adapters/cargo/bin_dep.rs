//! Cargo binary dep-info (`dep-*` in `.fingerprint/` / `build/*/fingerprint/`) codec and relocation.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::cache_common::dep_matches_unbumpable;

use super::{read_with_mtime, write_relocated};

/// Cargo binary dep-info entry kind (`EncodedDepInfo::serialize` format 1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BinDepKind {
    Package,
    Target,
    Absolute,
    Workspace,
}

pub(super) fn parse_cargo_binary_dep(data: &[u8]) -> Option<Vec<(BinDepKind, std::ops::Range<usize>)>> {
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> Option<std::ops::Range<usize>> {
        let end = at.checked_add(n).filter(|&e| e <= data.len())?;
        let r = *at..end;
        *at = end;
        Some(r)
    };
    let u8_ = |at: &mut usize| take(at, 1).map(|r| data[r.start]);
    let u32_ = |at: &mut usize| take(at, 4).and_then(|r| Some(u32::from_le_bytes(data[r].try_into().ok()?) as usize));
    let flag = |at: &mut usize| match u8_(at)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let bytes = |at: &mut usize| {
        let n = u32_(at)?;
        take(at, n)
    };
    if (u32_(&mut at)?, u8_(&mut at)?, u8_(&mut at)?) != (1, 0xff, 1) {
        return None;
    }
    let mut out = Vec::new();
    for _ in 0..u32_(&mut at)? {
        let kind = u8_(&mut at)?;
        let path = bytes(&mut at)?;
        if flag(&mut at)? {
            take(&mut at, 8)?;
            let c = bytes(&mut at)?;
            std::str::from_utf8(&data[c]).ok()?;
        }
        let abs = data[path.clone()].starts_with(b"/");
        let k = match (kind, abs) {
            (0, false) => BinDepKind::Package,
            (1, false) => BinDepKind::Target,
            (1, true) => BinDepKind::Absolute,
            (2, false) => BinDepKind::Workspace,
            _ => return None,
        };
        out.push((k, path));
    }
    for _ in 0..u32_(&mut at)? {
        let k = bytes(&mut at)?;
        std::str::from_utf8(&data[k]).ok()?;
        if flag(&mut at)? {
            let v = bytes(&mut at)?;
            std::str::from_utf8(&data[v]).ok()?;
        }
    }
    (at == data.len()).then_some(out)
}

pub(super) fn relocate_cargo_binary_dep(path: &Path, old: &str, new: &str) -> Result<Result<bool, String>> {
    let (data, orig_mtime) = read_with_mtime(path)?;
    if !data.windows(old.len()).any(|w| w == old.as_bytes()) {
        return Ok(Ok(false));
    }
    let Some(entries) = parse_cargo_binary_dep(&data) else {
        return Ok(Err("unsupported Cargo binary dep-info format".into()));
    };
    let mut out = Vec::with_capacity(data.len());
    let (mut cursor, mut changed) = (0usize, false);
    for (kind, range) in entries {
        if kind == BinDepKind::Absolute
            && let Ok(s) = std::str::from_utf8(&data[range.clone()])
            && let Some(rest) = s.strip_prefix(old)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            let replaced = format!("{new}{rest}");
            out.extend_from_slice(&data[cursor..range.start - 4]);
            out.extend_from_slice(&(replaced.len() as u32).to_le_bytes());
            out.extend_from_slice(replaced.as_bytes());
            cursor = range.end;
            changed = true;
        }
    }
    if !changed {
        return Ok(Ok(false));
    }
    out.extend_from_slice(&data[cursor..]);
    Ok(Ok(write_relocated(path, &out, orig_mtime)?))
}

pub(super) fn cargo_binary_dep_hits(
    data: &[u8],
    wctx: &super::watch::WatchCtx<'_>,
    unit_root: Option<&super::watch::PkgRoot>,
    strict_unproved: bool,
    dir_cache: &mut std::collections::HashMap<PathBuf, Option<String>>,
) -> Result<Option<String>> {
    let entries = parse_cargo_binary_dep(data).ok_or_else(|| anyhow::anyhow!("unsupported Cargo binary dep-info"))?;
    for (kind, range) in entries {
        if kind == BinDepKind::Target {
            continue;
        }
        let p = std::str::from_utf8(&data[range])?;
        if kind == BinDepKind::Package && !Path::new(p).is_absolute() {
            if let Some(root) = unit_root {
                if let Some(u) = super::watch::root_rel_hits(root, p, wctx, dir_cache) {
                    return Ok(Some(u));
                }
                continue;
            }
            if strict_unproved {
                return Ok(Some(wctx.unbumpable[0].clone()));
            }
        }
        if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, wctx.ws_rel, wctx.unbumpable, kind == BinDepKind::Package) {
            return Ok(Some(u.to_owned()));
        }
        if kind == BinDepKind::Absolute && Path::new(p).is_absolute() && let Some(u) = super::watch::trace_abs_hit(p, wctx, dir_cache) {
            return Ok(Some(u));
        }
    }
    Ok(None)
}
