//! `.ninja_log` validation and baseline-time bounding.

use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::check_ninja_dep;
use crate::adapters::{MtimeUnavailable, Stamp};

const NINJA_LOG_V5_NANOS_THRESHOLD: u64 = 1_000_000_000_000;
const NINJA_DEPS_MAGIC: &[u8] = b"# ninjadeps\n";
const NINJA_DEPS_U32_LEN: usize = 4;
const NINJA_DEPS_HEADER_LEN: usize = NINJA_DEPS_MAGIC.len() + NINJA_DEPS_U32_LEN;
const NINJA_DEPS_RECORD_DEPS_BIT: u32 = 0x8000_0000;
const NINJA_DEPS_RECORD_SIZE_MASK: u32 = 0x7fff_ffff;

/// Oldest `.ninja_log` restat time bounds `baseline`; future times are foreign.
///
/// When `legacy_sec` is true (2.15.x whole-second pool trees) and the log mtime has 0 ns:
/// - Rejects graphs where two live outputs share the same whole second with distinct sub-second
///   nanoseconds, since whole-second truncation collapsed their relative dependency order.
/// - When `upgrade_log_mtime` is true and the graph is unambiguous, advances `.ninja_log`'s own
///   mtime to the newest recorded restat time (clamped strictly before now) so a subsequent
///   `layr cache save` passes strict validation instead of skipping as `unknown`.
pub(crate) fn bound_by_ninja_log(
    path: &Path,
    baseline: &mut Option<Stamp>,
    legacy_sec: bool,
    upgrade_log_mtime: bool,
    legacy_secs: &mut HashMap<u64, u32>,
) -> Result<()> {
    let text = fs::read_to_string(path)?;
    let written = fs::metadata(path)?.modified()?;
    let w_dur = written.duration_since(UNIX_EPOCH).unwrap_or_default();
    let bad = |why: &str| MtimeUnavailable(format!("{why} in {}", path.display()));
    let sec_trunc = legacy_sec && w_dur.subsec_nanos() == 0;
    let unit: fn(u64) -> Duration = match text.lines().next() {
        Some("# ninja log v5") => |v| {
            // Ninja v5 wrote nanoseconds on Linux/macOS and whole seconds on older builds.
            if v >= NINJA_LOG_V5_NANOS_THRESHOLD { Duration::from_nanos(v) } else { Duration::from_secs(v) }
        },
        Some("# ninja log v6" | "# ninja log v7") => Duration::from_nanos,
        _ => bail!(bad("unknown Ninja log format")),
    };
    let mut latest_by_out = HashMap::new();
    let mut max_at = Duration::ZERO;
    for line in text.lines().skip(1) {
        let mut f = line.split('\t');
        let (Some(Ok(_)), Some(Ok(_)), Some(Ok(at)), Some(out), Some(hash), None) = (
            f.next().map(str::parse::<u64>),
            f.next().map(str::parse::<u64>),
            f.next().map(|t| t.parse().map(unit)),
            f.next(),
            f.next(),
            f.next(),
        ) else {
            bail!(bad("malformed record"));
        };
        let Some(entry_time) = UNIX_EPOCH.checked_add(at).filter(|_| !out.is_empty() && !hash.is_empty()) else {
            bail!(bad("malformed record"));
        };
        let is_future = if sec_trunc { at.as_secs() > w_dur.as_secs() } else { entry_time > written };
        if is_future {
            bail!(bad("record after the last write"));
        }
        if !at.is_zero() {
            latest_by_out.insert(out, at);
            if at > max_at {
                max_at = at;
            }
            let st = (at.as_secs() as i64, if sec_trunc { 0 } else { at.subsec_nanos() });
            crate::inputs::lower_to(baseline, st);
        }
    }
    if sec_trunc {
        // Check sub-second ambiguity across all `.ninja_log` files in the restored tree.
        for at in latest_by_out.values() {
            if *legacy_secs.entry(at.as_secs()).or_insert(at.subsec_nanos()) != at.subsec_nanos() {
                bail!(bad("ambiguous sub-second output ordering in legacy Ninja log"));
            }
        }
        if upgrade_log_mtime
            && let Some(target) = UNIX_EPOCH.checked_add(max_at)
            && target > written
            && target < SystemTime::now()
        {
            let f = fs::File::open(path)?;
            layr_objects::fsutil::set_mtime(&f, target)?;
        }
    }
    Ok(())
}

pub(super) fn verify_ninja_deps(
    path: &Path,
    root: &Path,
    old_prefix: Option<&str>,
    new_prefix: &str,
    base_rel: Option<&str>,
    unbumpable: &[String],
) -> Result<()> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if raw.len() < NINJA_DEPS_HEADER_LEN || &raw[..NINJA_DEPS_MAGIC.len()] != NINJA_DEPS_MAGIC {
        bail!("unsupported_format: corrupted .ninja_deps header in {}", path.display());
    }
    let version = u32::from_le_bytes(raw[NINJA_DEPS_MAGIC.len()..NINJA_DEPS_HEADER_LEN].try_into()?);
    if !crate::adapters::registry::format_versions("ninja").contains(&version) {
        bail!("unsupported_format: unsupported .ninja_deps version {version} in {}", path.display());
    }
    let mut pos = NINJA_DEPS_HEADER_LEN;
    while pos + NINJA_DEPS_U32_LEN <= raw.len() {
        let header = u32::from_le_bytes(raw[pos..pos + NINJA_DEPS_U32_LEN].try_into()?);
        pos += NINJA_DEPS_U32_LEN;
        let (is_deps, size) = ((header & NINJA_DEPS_RECORD_DEPS_BIT) != 0, (header & NINJA_DEPS_RECORD_SIZE_MASK) as usize);
        if size == 0 || pos + size > raw.len() {
            bail!("truncated .ninja_deps record at offset {pos} in {}", path.display());
        }
        let payload = &raw[pos..pos + size];
        pos += size;
        if !is_deps {
            let name = payload
                .len()
                .checked_sub(NINJA_DEPS_U32_LEN)
                .map(|end| &payload[..end])
                .with_context(|| format!("malformed .ninja_deps path record in {}", path.display()))?;
            let dep_path = std::str::from_utf8(name)
                .with_context(|| format!("invalid UTF-8 path in {}", path.display()))?
                .trim_end_matches('\0');
            check_ninja_dep(dep_path, path, None, root, old_prefix, new_prefix, base_rel, unbumpable)?;
        }
    }
    Ok(())
}

fn is_win_abs(p: &str) -> bool {
    let b = p.as_bytes();
    p.starts_with("\\\\") || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'))
}

fn has_path_prefix(p: &str, prefix: &str, ci: bool) -> bool {
    if prefix.is_empty() || p.len() < prefix.len() {
        return false;
    }
    let head_ok = if ci {
        p.is_char_boundary(prefix.len()) && p[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        p.starts_with(prefix)
    };
    if !head_ok {
        return false;
    }
    prefix.ends_with(['/', '\\']) || matches!(p.as_bytes().get(prefix.len()), None | Some(b'/' | b'\\'))
}

pub(super) fn is_foreign_abs_path(p: &str, old_prefix: Option<&str>, new_prefix: &str) -> bool {
    let win = is_win_abs(p);
    if !p.starts_with('/') && !win {
        return false;
    }
    if old_prefix.is_some_and(|old| !old.is_empty() && old != new_prefix && has_path_prefix(p, old, win)) {
        return true;
    }
    if has_path_prefix(p, new_prefix, win) {
        return false;
    }
    if win {
        let lower = p.to_ascii_lowercase().replace('\\', "/");
        return !["/windows/", "/program files/", "/program files (x86)/"].iter().any(|s| lower[2..].starts_with(s));
    }
    const SYS: &[&str] = &["/usr/", "/lib/", "/lib64/", "/Library/", "/System/", "/Applications/", "/opt/", "/nix/"];
    !SYS.iter().any(|s| p.starts_with(s))
}
