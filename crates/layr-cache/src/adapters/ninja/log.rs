//! `.ninja_log` validation and baseline-time bounding.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::check_ninja_dep;
use crate::adapters::{MtimeUnavailable, Stamp};

const NINJA_LOG_V5_NANOS_THRESHOLD: u64 = 1_000_000_000_000;
const NINJA_DEPS_MAGIC: &[u8] = b"# ninjadeps\n";
const NINJA_DEPS_U32_LEN: usize = 4;
const NINJA_DEPS_HEADER_LEN: usize = NINJA_DEPS_MAGIC.len() + NINJA_DEPS_U32_LEN;
const NINJA_DEPS_RECORD_DEPS_BIT: u32 = 0x8000_0000;
const NINJA_DEPS_RECORD_SIZE_MASK: u32 = 0x7fff_ffff;

pub(crate) fn ninja_log_v5_duration(raw: u64) -> (Duration, bool) {
    let secs = raw < NINJA_LOG_V5_NANOS_THRESHOLD;
    (if secs { Duration::from_secs(raw) } else { Duration::from_nanos(raw) }, secs)
}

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
        Some("# ninja log v5") => |v| ninja_log_v5_duration(v).0,
        Some("# ninja log v6" | "# ninja log v7") => Duration::from_nanos,
        _ => bail!(bad("unknown Ninja log format")),
    };
    let mut latest_by_out: HashMap<&str, Duration> = HashMap::new();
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

pub(crate) fn le_u32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + NINJA_DEPS_U32_LEN].try_into().unwrap())
}

pub(crate) fn parse_ninja_deps_records(
    raw: &[u8],
    strict: bool,
    mut on_rec: impl FnMut(u32, bool, &[u8]) -> Result<bool>,
) -> Result<()> {
    if raw.len() < NINJA_DEPS_HEADER_LEN || &raw[..NINJA_DEPS_MAGIC.len()] != NINJA_DEPS_MAGIC {
        bail!("unsupported_format: corrupted .ninja_deps header");
    }
    let ver = le_u32(raw, NINJA_DEPS_MAGIC.len());
    if !crate::adapters::registry::format_versions("ninja").contains(&ver) {
        bail!("unsupported_format: unsupported .ninja_deps version {ver}");
    }
    let mut pos = NINJA_DEPS_HEADER_LEN;
    while pos + NINJA_DEPS_U32_LEN <= raw.len() {
        let hdr = le_u32(raw, pos);
        pos += NINJA_DEPS_U32_LEN;
        let (is_deps, size) = ((hdr & NINJA_DEPS_RECORD_DEPS_BIT) != 0, (hdr & NINJA_DEPS_RECORD_SIZE_MASK) as usize);
        if size == 0 || pos + size > raw.len() || (!strict && size % NINJA_DEPS_U32_LEN != 0) {
            if strict {
                bail!("truncated .ninja_deps record at offset {pos}");
            }
            break;
        }
        let payload = &raw[pos..pos + size];
        pos += size;
        if !on_rec(ver, is_deps, payload)? {
            break;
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
    parse_ninja_deps_records(&raw, true, |_, is_deps, payload| {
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
        Ok(true)
    })
    .map_err(|e| if e.to_string().contains(" in ") { e } else { anyhow::anyhow!("{e} in {}", path.display()) })
}
