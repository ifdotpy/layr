//! Cargo binary dep-info (`dep-*` in `.fingerprint/` / `build/*/fingerprint/`) codec and relocation.

use anyhow::Result;
use std::path::Path;

use crate::cache_common::dep_matches_unbumpable;

use super::{read_with_mtime, write_relocated};

/// Cargo binary dep-info entry kind (`EncodedDepInfo::serialize` format 1).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BinDepKind {
    Package,
    Target,
    Absolute,
    Workspace,
}

fn parse_cargo_binary_dep(data: &[u8]) -> Option<Vec<(BinDepKind, std::ops::Range<usize>)>> {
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

pub(super) fn cargo_binary_dep_hits<'a>(
    data: &[u8],
    root: &Path,
    new_prefix: &str,
    old_prefix: Option<&str>,
    ws_rel: Option<&str>,
    pkg_scope: Option<&[String]>,
    unbumpable: &'a [String],
) -> Result<Option<&'a str>> {
    let entries = parse_cargo_binary_dep(data).ok_or_else(|| anyhow::anyhow!("unsupported Cargo binary dep-info"))?;
    for (kind, range) in entries {
        if kind == BinDepKind::Target {
            continue;
        }
        let p = std::str::from_utf8(&data[range])?;
        if kind == BinDepKind::Package {
            let rel_p = !p.starts_with('/') && !(p.len() >= 3 && p.as_bytes()[0].is_ascii_alphabetic() && p.as_bytes()[1] == b':');
            match pkg_scope {
                Some([]) if rel_p && !p.split(['/', '\\']).any(|s| s == "..") => continue,
                Some(bases) if !bases.is_empty() => {
                    for b in bases {
                        if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, Some(b), unbumpable, false) {
                            return Ok(Some(u));
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }
        if let Some(u) = dep_matches_unbumpable(p, root, new_prefix, old_prefix, ws_rel, unbumpable, kind == BinDepKind::Package) {
            return Ok(Some(u));
        }
    }
    Ok(None)
}
