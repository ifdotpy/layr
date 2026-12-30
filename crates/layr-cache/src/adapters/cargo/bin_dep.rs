//! Cargo binary dep-info (`dep-*` in `.fingerprint/` / `build/*/fingerprint/`) codec and relocation.

use anyhow::Result;
use std::path::Path;

use crate::cache_common::{dep_matches_unbumpable, is_abs_dep_bytes};

use super::{read_with_mtime, write_relocated};

const DEP_INFO_VERSION: u32 = 1;
const DEP_INFO_TAG: u8 = 0xff;
const DEP_INFO_SUBVER: u8 = 1;
const CHECKSUM_HEADER_LEN: usize = 8;
const U32_LEN: usize = 4;
const RAW_KIND_PACKAGE: u8 = 0;
const RAW_KIND_TARGET_OR_ABS: u8 = 1;
const RAW_KIND_WORKSPACE: u8 = 2;

/// Cargo binary dep-info entry kind (`EncodedDepInfo::serialize` format 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinDepKind {
    Package,
    Target,
    Absolute,
    Workspace,
}

pub(super) type BinDepEntries = Vec<(BinDepKind, std::ops::Range<usize>)>;

pub(super) fn parse_cargo_binary_dep(data: &[u8]) -> Option<BinDepEntries> {
    let mut at = 0usize;
    let take = |at: &mut usize, n: usize| -> Option<std::ops::Range<usize>> {
        let end = at.checked_add(n).filter(|&e| e <= data.len())?;
        let r = *at..end;
        *at = end;
        Some(r)
    };
    let u8_ = |at: &mut usize| take(at, 1).map(|r| data[r.start]);
    let u32_ = |at: &mut usize| take(at, U32_LEN).and_then(|r| Some(u32::from_le_bytes(data[r].try_into().ok()?) as usize));
    let flag = |at: &mut usize| match u8_(at)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    };
    let bytes = |at: &mut usize| {
        let n = u32_(at)?;
        take(at, n)
    };
    if (u32_(&mut at)?, u8_(&mut at)?, u8_(&mut at)?) != (DEP_INFO_VERSION as usize, DEP_INFO_TAG, DEP_INFO_SUBVER) {
        return None;
    }
    let mut out = Vec::new();
    for _ in 0..u32_(&mut at)? {
        let kind = u8_(&mut at)?;
        let path = bytes(&mut at)?;
        if flag(&mut at)? {
            take(&mut at, CHECKSUM_HEADER_LEN)?;
            let c = bytes(&mut at)?;
            std::str::from_utf8(&data[c]).ok()?;
        }
        let abs = is_abs_dep_bytes(&data[path.clone()]);
        let k = match (kind, abs) {
            (RAW_KIND_PACKAGE, false) => BinDepKind::Package,
            (RAW_KIND_TARGET_OR_ABS, false) => BinDepKind::Target,
            (RAW_KIND_TARGET_OR_ABS, true) => BinDepKind::Absolute,
            (RAW_KIND_WORKSPACE, false) => BinDepKind::Workspace,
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

pub(super) fn relocate_cargo_binary_dep(path: &Path, pairs: &[(String, String)]) -> Result<Result<bool, String>> {
    let (data, orig_mtime) = read_with_mtime(path)?;
    if !pairs.iter().any(|(old, _)| !old.is_empty() && data.windows(old.len()).any(|w| w == old.as_bytes())) {
        return Ok(Ok(false));
    }
    let Some(entries) = parse_cargo_binary_dep(&data) else {
        return Ok(Err("unsupported Cargo binary dep-info format".into()));
    };
    let mut out = Vec::with_capacity(data.len());
    let (mut cursor, mut changed) = (0usize, false);
    // Only rewrite BinDepKind::Absolute file paths; the trailing env-dep table stays untouched
    // so Cargo natively compares recorded compile-time env values against the live environment.
    for (kind, range) in entries {
        if kind == BinDepKind::Absolute
            && let Ok(s) = std::str::from_utf8(&data[range.clone()])
            && let Some((new, rest)) = pairs.iter().find_map(|(old, new)| {
                if old.is_empty() {
                    return None;
                }
                let rest = s.strip_prefix(old.as_str())?;
                (rest.is_empty() || rest.starts_with('/') || (cfg!(windows) && rest.starts_with('\\')))
                    .then_some((new.as_str(), rest))
            })
        {
            let replaced = format!("{new}{rest}");
            out.extend_from_slice(&data[cursor..range.start - U32_LEN]);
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
    dir_cache: &mut super::watch::DirHits,
) -> Result<Option<String>> {
    let Some(entries) = parse_cargo_binary_dep(data) else {
        return Ok(Some(wctx.unbumpable[0].clone()));
    };
    for (kind, range) in entries {
        if kind == BinDepKind::Target {
            continue;
        }
        let p = std::str::from_utf8(&data[range])?;
        if kind == BinDepKind::Package && !Path::new(p).is_absolute() {
            let Some(root) = unit_root else {
                return Ok(Some(wctx.unbumpable[0].clone()));
            };
            if let Some(u) = super::watch::root_rel_hits(root, p, wctx, dir_cache) {
                return Ok(Some(u));
            }
            continue;
        }
        if let Some(u) =
            dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, wctx.ws_rel, wctx.unbumpable, false)
        {
            return Ok(Some(u.to_owned()));
        }
        if kind == BinDepKind::Absolute
            && Path::new(p).is_absolute()
            && let Some(u) = super::watch::trace_abs_hit(p, wctx, dir_cache)
        {
            return Ok(Some(u));
        }
    }
    Ok(None)
}
