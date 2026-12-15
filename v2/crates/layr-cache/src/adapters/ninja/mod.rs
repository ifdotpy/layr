//! Ninja / GN / Siso build-graph relocation adapter.

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use super::cargo::clamp_file_mtime_to_baseline;
use super::{
    clamp_baseline_mtime, executable_path, normalize_prefix, workspace_binary_at,
    workspace_version, CacheAdapter, CacheOriginMeta, RelocateContext, RelocateReport,
    CACHE_META_FILE, C_DRIVERS,
};

/// reports `baseline_mtime` for `LayrFS` deterministic `mtime` (ADR-0005, ADR-0006).
#[derive(Clone, Copy, Debug, Default)]
pub struct NinjaAdapter;

const NINJA_DEPS_MAGIC: &[u8; 12] = b"# ninjadeps\n";

impl CacheAdapter for NinjaAdapter {
    fn uses_mtime(&self) -> bool { true }
    fn in_workspace(&self) -> bool { true }

    fn checkout_identity(&self, _: &str, root: &Path) -> Option<String> {
        checkout_revisions(root, &[CLANG_REVISION, RUST_REVISION])
    }

    fn identity(&self, name: &str, root: &Path) -> Option<String> {
        let name = &*name.to_ascii_lowercase();
        let probe = || {
            let revisions = self.checkout_identity(name, root)?;
            // A graph can mix drivers. Neither clang++ nor c++ has to be an
            // alias of the C compiler, even in a checkout with pinned tools.
            let search = std::env::var("PATH").ok()?;
            let drivers = C_DRIVERS.par_iter().filter_map(|&bin| {
                let path = executable_path(bin, &search, root)?;
                Some(workspace_binary_at(bin, root, &path).map(|id| (bin, id)))
            }).collect::<Option<Vec<_>>>()?;
            if drivers.is_empty() && !root.join(CLANG_REVISION).is_file() { return None; }
            let compiler = blake3::hash(&serde_json::to_vec(&drivers).ok()?);
            let builder = match name {
                "siso" => workspace_version("siso", root)?,
                "gn" => workspace_version("gn", root).unwrap_or_default(),
                _ => workspace_version("ninja", root).unwrap_or_default(),
            };
            Some(format!("{name}:{compiler}:{revisions}:{builder}"))
        };
        Some(probe().unwrap_or_else(|| format!("{name}-unknown")))
    }

    fn name(&self) -> &'static str { "ninja" }

    fn relocate(&self, ctx: &RelocateContext) -> Result<RelocateReport> {
        let meta = CacheOriginMeta::load(&ctx.cache_dir)?;
        let old = ctx.old_root.as_deref().or_else(|| meta.as_ref()?.origin_root.as_deref().map(Path::new));
        let baseline = clamp_baseline_mtime(ctx.baseline_mtime);
        let mut rep = RelocateReport { baseline_mtime: Some(baseline), ..Default::default() };
        verify_graph(&ctx.cache_dir, old, ctx, baseline, &mut rep)?;
        if rep.checked_files == 0 && fs::read_dir(&ctx.cache_dir)?.any(|e| e.is_ok_and(|e| e.file_name() != CACHE_META_FILE)) {
            bail!("unsupported_format: no build graph in {}", ctx.cache_rel_path);
        }
        Ok(rep)
    }
}

// Chromium writes these revision files when installing its hermetic compilers.
// Read them as data. Never execute a binary just because it is in a checkout.
pub(crate) const CLANG_REVISION: &str = "third_party/llvm-build/Release+Asserts/cr_build_revision";
pub(crate) const RUST_REVISION: &str = "third_party/rust-toolchain/VERSION";

pub(crate) fn checkout_revisions(root: &Path, paths: &[&str]) -> Option<String> {
    let mut hash = blake3::Hasher::new();
    for rel in paths {
        let path = root.join(rel);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_file() && (1..=4096).contains(&meta.len()) => {}
            _ => return None,
        }
        let bytes = fs::read(path).ok()?;
        hash.update(rel.as_bytes()).update(blake3::hash(&bytes).as_bytes());
    }
    Some(hash.finalize().to_hex().to_string())
}

/// An output ahead of the local clock could mask even a newly edited input.
#[derive(Debug)]
pub(crate) struct FutureOutput(PathBuf);

impl std::fmt::Display for FutureOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cached output {} is ahead of the local clock", self.0.display())
    }
}

impl std::error::Error for FutureOutput {}

fn verify_graph(dir: &Path, old: Option<&Path>, ctx: &RelocateContext, baseline: i64, report: &mut RelocateReport) -> Result<()> {
    let root = &ctx.new_root;
    let old_prefix = old.map(normalize_prefix);
    let new_prefix = normalize_prefix(root);
    let mut siso = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // The freshly written origin record follows the FUSE upper clock.
        // It is owned by Layr, never an output of the build graph.
        if dir == ctx.cache_dir && entry.file_name() == CACHE_META_FILE { continue; }
        let path = entry.path();
        let meta = entry.metadata()?;
        let kind = meta.file_type();
        if kind.is_file() && meta.modified()? > SystemTime::now() {
            bail!(FutureOutput(path));
        }
        if kind.is_dir() {
            verify_graph(&path, old, ctx, baseline, report)?;
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".siso_deps" && !dir.join(".siso_fs_state").is_file() {
            bail!("unsupported_format: Siso dependencies without filesystem state");
        }
        if name.ends_with(".ninja") || matches!(&*name, "build.ninja.d" | "args.gn" | ".ninja_deps" | ".siso_fs_state") {
            if !kind.is_file() { bail!("unsafe build metadata {}", path.display()); }
            match &*name {
                ".ninja_deps" => verify_ninja_deps(&path, old_prefix.as_deref(), &new_prefix)?,
                ".siso_fs_state" => siso = true,
                _ => verify_ninja_file(&path, old_prefix.as_deref(), &new_prefix)?,
            }
            report.checked_files += 1;
        }
        if kind.is_file() && matches!(&*name, ".ninja_log" | ".ninja_deps" | "build.ninja") {
            clamp_file_mtime_to_baseline(&path, baseline, false)?;
        }
    }
    // Relocation consumes Siso's journal. Finish verifying this directory
    // before allowing Siso to modify its entries at their final paths.
    if siso {
        let from = old.context("missing original Siso workspace")?;
        if from != root {
            let output = Command::new("siso").current_dir(root).args(["fs", "relocate", "-C"])
                .arg(dir).arg("-from").arg(from).output().context("siso fs relocate")?;
            if !output.status.success() {
                bail!("siso fs relocate: {}", String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("failed"));
            }
            report.rewritten_files += 1;
        }
    }
    Ok(())
}

fn verify_ninja_file(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<()> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.contains(&0) {
        bail!("corrupted ninja file (NUL byte) in {}", path.display());
    }
    let text = std::str::from_utf8(&bytes)
        .with_context(|| format!("corrupted ninja file (invalid UTF-8) in {}", path.display()))?;

    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(old) = old_prefix {
            if !old.is_empty() && old != new_prefix && trimmed.contains(old) {
                bail!(
                    "foreign absolute path '{}' found in {}:{}",
                    old,
                    path.display(),
                    idx + 1
                );
            }
        }
        // Check path tokens in `build`, `include`, `subninja`, and `default` directives
        if trimmed.starts_with("build ")
            || trimmed.starts_with("include ")
            || trimmed.starts_with("subninja ")
            || trimmed.starts_with("default ")
        {
            for token in trimmed.split_whitespace().skip(1) {
                let clean = token.trim_end_matches(':');
                if is_foreign_abs_path(clean, old_prefix, new_prefix) {
                    bail!(
                        "foreign absolute path '{}' in {}:{}",
                        clean,
                        path.display(),
                        idx + 1
                    );
                }
            }
        }
    }
    Ok(())
}

fn verify_ninja_deps(path: &Path, old_prefix: Option<&str>, new_prefix: &str) -> Result<()> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if raw.len() < 16 || &raw[..12] != NINJA_DEPS_MAGIC {
        bail!("unsupported_format: corrupted .ninja_deps header in {}", path.display());
    }
    let version = u32::from_le_bytes(raw[12..16].try_into()?);
    if !super::registry::format_versions("ninja").contains(&version) {
        bail!("unsupported_format: unsupported .ninja_deps version {version} in {}", path.display());
    }

    let mut pos = 16usize;
    while pos + 4 <= raw.len() {
        let header = u32::from_le_bytes(raw[pos..pos + 4].try_into()?);
        pos += 4;
        let is_deps = (header & 0x8000_0000) != 0;
        let size = (header & 0x7fff_ffff) as usize;
        if size == 0 || pos + size > raw.len() {
            bail!("truncated .ninja_deps record at offset {pos} in {}", path.display());
        }
        let payload = &raw[pos..pos + size];
        pos += size;

        if !is_deps {
            if payload.len() < 4 {
                bail!("malformed .ninja_deps path record in {}", path.display());
            }
            // Path string is padded with trailing NUL bytes, followed by 4-byte checksum
            let mut str_end = payload.len() - 4;
            while str_end > 0 && payload[str_end - 1] == 0 {
                str_end -= 1;
            }
            let dep_path = std::str::from_utf8(&payload[..str_end])
                .with_context(|| format!("invalid UTF-8 path in {}", path.display()))?;
            if is_foreign_abs_path(dep_path, old_prefix, new_prefix) {
                bail!("foreign absolute path '{}' in {}", dep_path, path.display());
            }
        }
    }
    Ok(())
}

fn is_foreign_abs_path(p: &str, old_prefix: Option<&str>, new_prefix: &str) -> bool {
    if !p.starts_with('/') {
        return false;
    }
    if let Some(old) = old_prefix {
        if !old.is_empty() && old != new_prefix && p.starts_with(old) {
            return true;
        }
    }
    if !new_prefix.is_empty() && p.starts_with(new_prefix) {
        return false;
    }
    // Allow standard read-only system toolchain/SDK paths
    const ALLOWED_SYSTEM_PREFIXES: &[&str] = &[
        "/usr/",
        "/lib/",
        "/lib64/",
        "/Library/",
        "/System/",
        "/Applications/",
        "/opt/",
        "/nix/",
    ];
    !ALLOWED_SYSTEM_PREFIXES.iter().any(|sys| p.starts_with(sys))
}
