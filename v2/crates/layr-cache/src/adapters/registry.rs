//! Sharded adapter registry: directory hierarchy `src/adapters/<tool>/` is the
//! single source of truth for version gates, L0 format corpora, `v2/SUPPORTED_ADAPTERS.md`,
//! and `v2/adapters.json` (which drives `.github/workflows/canary-v2.yml`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Canonical sorted list of adapter directories under `src/adapters/`.
/// Verified against the real filesystem in `registry::tests` so no folder can drift.
pub const ADAPTER_FOLDERS: &[&str] = &["cargo", "exec", "ninja", "node"];

pub type Semver = [u32; 3];

/// Version gate for one adapter operation:
/// - `from`: inclusive lower bound (`version >= from`)
/// - `until`: optional exclusive upper bound (`version < until`)
/// - `except`: exact denied versions
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionGate {
    pub op: String,
    pub program: String,
    pub from: Semver,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Semver>,
    #[serde(default)]
    pub except: Vec<Semver>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lockfile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detect_prefixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detect_contains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detect_aliases: Vec<String>,
}

impl VersionGate {
    /// Return true iff `version` is admitted by this gate (`>= from`, `< until`, not in `except`).
    pub fn admits(&self, version: Semver) -> bool {
        version >= self.from
            && self.until.is_none_or(|u| version < u)
            && !self.except.contains(&version)
    }

    pub fn check(&self, adapter_id: &str, version: Semver) -> Result<()> {
        if self.admits(version) {
            return Ok(());
        }
        let until = self.until.map(fmt_ver).unwrap_or_else(|| "none".to_string());
        let except: Vec<_> = self.except.iter().copied().map(fmt_ver).collect();
        bail!(
            "unsupported_version: adapter '{adapter_id}' op '{}' rejects {} {} (requires >={}, <{}, except {:?})",
            self.op, self.program, fmt_ver(version), fmt_ver(self.from), until, except,
        );
    }
}

/// Deserialized from `src/adapters/<folder>/adapter.toml`.
/// Intentionally omits `id`, `name`, and `formats_dir` (`deny_unknown_fields`):
/// the enclosing directory name IS the adapter ID and `<folder>/formats/` IS the corpus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterManifest {
    pub display: String,
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub program_aliases: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_path_alias: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ungated_lockfiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_lockfile_for_alias: Option<String>,
    pub canary_channel: String,
    pub parses_formats: bool,
    #[serde(default)]
    pub format_versions: Vec<u32>,
    pub ops: Vec<VersionGate>,
}

/// Complete resolved record for one adapter directory (id derived from folder name).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedAdapter {
    pub id: String,
    pub display: String,
    pub aliases: Vec<String>,
    pub canary_channel: String,
    pub parses_formats: bool,
    pub format_versions: Vec<u32>,
    pub formats: Vec<String>,
    pub ops: Vec<VersionGate>,
}

fn sorted_child_dirs(dir: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("read dir {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_dir() { out.push(entry.file_name().to_string_lossy().into_owned()); }
    }
    out.sort();
    Ok(out)
}

/// Load a single adapter manifest from `<adapters_dir>/<id>/adapter.toml` and discover its `formats/*/`.
pub fn load_adapter_dir(adapters_dir: &Path, id: &str) -> Result<ResolvedAdapter> {
    let dir = adapters_dir.join(id);
    let toml_path = dir.join("adapter.toml");
    let raw = fs::read_to_string(&toml_path).with_context(|| format!("read {}", toml_path.display()))?;
    let manifest: AdapterManifest =
        toml::from_str(&raw).with_context(|| format!("parse {}", toml_path.display()))?;
    let formats_dir = dir.join("formats");
    let formats = if formats_dir.is_dir() { sorted_child_dirs(&formats_dir)? } else { Vec::new() };
    Ok(ResolvedAdapter {
        id: id.to_string(),
        display: manifest.display,
        aliases: manifest.aliases,
        canary_channel: manifest.canary_channel,
        parses_formats: manifest.parses_formats,
        format_versions: manifest.format_versions,
        formats,
        ops: manifest.ops,
    })
}

/// Discover and load all adapter folders directly from `adapters_dir` (sorted by folder name).
pub fn load_all_from_dir(adapters_dir: &Path) -> Result<Vec<ResolvedAdapter>> {
    sorted_child_dirs(adapters_dir)?
        .into_iter()
        .map(|id| load_adapter_dir(adapters_dir, &id))
        .collect()
}

/// Built-in manifests embedded at compile time directly from each adapter's `adapter.toml`,
/// parsed once per process.
pub fn builtin_manifests() -> &'static BTreeMap<&'static str, AdapterManifest> {
    static CACHE: OnceLock<BTreeMap<&'static str, AdapterManifest>> = OnceLock::new();
    CACHE.get_or_init(|| {
        [
            ("cargo", include_str!("cargo/adapter.toml")),
            ("exec", include_str!("exec/adapter.toml")),
            ("ninja", include_str!("ninja/adapter.toml")),
            ("node", include_str!("node/adapter.toml")),
        ]
        .into_iter()
        .map(|(id, src)| {
            let m = toml::from_str(src).unwrap_or_else(|e| panic!("invalid embedded adapters/{id}/adapter.toml: {e}"));
            (id, m)
        })
        .collect()
    })
}

/// Resolve a lowercase adapter alias directly from the embedded `adapter.toml` manifests.
/// Returns `(adapter_id, canonical_alias)`. Panics during first init if any alias is duplicated.
pub fn resolve_alias(lower_name: &str) -> Option<(&'static str, &'static str)> {
    static ALIASES: OnceLock<BTreeMap<&'static str, (&'static str, &'static str)>> = OnceLock::new();
    ALIASES.get_or_init(|| {
        let mut map = BTreeMap::new();
        for (&id, manifest) in builtin_manifests() {
            for alias in &manifest.aliases {
                let a = alias.as_str();
                if let Some((prev, _)) = map.insert(a, (id, a)) {
                    panic!("duplicate adapter alias '{a}' declared in both '{prev}' and '{id}'");
                }
            }
        }
        map
    }).get(lower_name).copied()
}

/// Return declared supported binary format versions (e.g. `.ninja_deps` `[3, 4]`) for an adapter.
pub fn format_versions(adapter_id: &str) -> &'static [u32] {
    builtin_manifests().get(adapter_id).map(|m| m.format_versions.as_slice()).unwrap_or(&[])
}

/// Map a relative cache path (e.g. `"target"`, `"apps/web/node_modules"`) to its declared
/// adapter alias using `default_paths` in `adapters/*/adapter.toml`, or `"none"`.
pub fn adapter_for_default_path(rel_path: &str) -> &'static str {
    let clean = rel_path.trim().trim_matches('/');
    for (&id, manifest) in builtin_manifests() {
        for pat in &manifest.default_paths {
            if clean == pat || clean.ends_with(&format!("/{pat}")) {
                return manifest.default_path_alias.as_deref().unwrap_or(id);
            }
        }
    }
    "none"
}

/// Return `(prefix, dir)` pairs from `repo_root` through every ancestor directory of `cache_rel_path`.
pub(crate) fn cache_ancestor_dirs(
    repo_root: &Path,
    cache_rel_path: Option<&Path>,
) -> Result<Vec<(String, PathBuf)>> {
    let mut dirs = vec![(String::new(), repo_root.to_path_buf())];
    if let Some(parent) = cache_rel_path.and_then(Path::parent) {
        let (mut cur, mut prefix) = (PathBuf::new(), String::new());
        for comp in parent.components() {
            match comp {
                Component::Normal(seg) => {
                    cur.push(seg);
                    prefix.push_str(&seg.to_string_lossy());
                    prefix.push('/');
                    dirs.push((prefix.clone(), repo_root.join(&cur)));
                }
                Component::CurDir => {}
                _ => bail!("invalid cache relative path {}", parent.display()),
            }
        }
    }
    Ok(dirs)
}

/// Verify that `path`, if present (not `NotFound`), resolves to a regular file inside `canon_root`.
pub(crate) fn checked_workspace_file(canon_root: &Path, path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    }
    let canon_p = fs::canonicalize(path).with_context(|| format!("resolve lockfile {}", path.display()))?;
    if !canon_p.starts_with(canon_root) {
        bail!("lockfile {} escapes workspace root", path.display());
    }
    if !canon_p.is_file() {
        bail!("lockfile {} is not a regular file", path.display());
    }
    Ok(Some(canon_p))
}

fn deepest_workspace_dir(canon_root: &Path, dirs: &[(String, PathBuf)]) -> PathBuf {
    dirs.iter()
        .rev()
        .find_map(|(_, d)| fs::canonicalize(d).ok().filter(|c| c.starts_with(canon_root) && c.is_dir()))
        .unwrap_or_else(|| canon_root.to_path_buf())
}

fn resolve_gate_targets(
    adapter_id: &str,
    canonical_alias: &str,
    op: &str,
    workspace_root: Option<&Path>,
    cache_rel_path: Option<&Path>,
) -> Result<Vec<(&'static VersionGate, Vec<PathBuf>)>> {
    let Some(manifest) = builtin_manifests().get(adapter_id) else { return Ok(Vec::new()); };
    let program_hint = manifest.program_aliases.get(canonical_alias).map(String::as_str).unwrap_or(canonical_alias);
    let (canon_root, dirs, deepest) = match workspace_root {
        Some(root) => {
            let cr = fs::canonicalize(root).with_context(|| format!("canonicalize workspace root {}", root.display()))?;
            let ds = cache_ancestor_dirs(root, cache_rel_path)?;
            let deep = deepest_workspace_dir(&cr, &ds);
            (Some(cr), ds, Some(deep))
        }
        None => (None, Vec::new(), None),
    };
    let mut matched: Vec<(&'static VersionGate, Vec<PathBuf>)> = manifest
        .ops.iter()
        .filter(|g| g.op == op && g.program == program_hint)
        .map(|g| (g, deepest.iter().cloned().collect()))
        .collect();
    let lockfile_ops: Vec<&'static VersionGate> = manifest.ops.iter().filter(|g| g.op == op && g.lockfile.is_some()).collect();

    if !lockfile_ops.is_empty() {
        let requires_lockfile = manifest.require_lockfile_for_alias.as_deref() == Some(canonical_alias);
        if let (Some(root), Some(cr), Some(deep)) = (workspace_root, canon_root.as_deref(), deepest.as_ref()) {
            let mut has_ungated = false;
            for (_, dir) in &dirs {
                for g in &lockfile_ops {
                    if let Some(lf) = g.lockfile.as_deref()
                        && checked_workspace_file(cr, &dir.join(lf))?.is_some()
                    {
                        let probe_dir = fs::canonicalize(dir).with_context(|| format!("canonicalize {}", dir.display()))?;
                        if !probe_dir.starts_with(cr) { bail!("lockfile directory {} escapes workspace root", dir.display()); }
                        if let Some((_, targets)) = matched.iter_mut().find(|(m, _)| m.program == g.program) {
                            if !targets.contains(&probe_dir) { targets.push(probe_dir); }
                        } else {
                            let mut targets = vec![probe_dir];
                            if !targets.contains(deep) { targets.push(deep.clone()); }
                            matched.push((g, targets));
                        }
                    }
                }
                for lf in &manifest.ungated_lockfiles {
                    if checked_workspace_file(cr, &dir.join(lf))?.is_some() { has_ungated = true; }
                }
            }
            if matched.is_empty() && !has_ungated && requires_lockfile {
                bail!("unsupported_version: adapter '{adapter_id}' cannot resolve package-manager gate without a recognized lockfile in {}", root.display());
            }
        } else if requires_lockfile {
            bail!("unsupported_version: adapter '{adapter_id}' requires workspace context to resolve package-manager gate");
        }
    }
    Ok(matched)
}

/// Resolve all applicable `VersionGate`s for `(adapter_id, canonical_alias, op)` purely from
/// declarative metadata in `adapter.toml` (`program_aliases`, `lockfile`, `ungated_lockfiles`,
/// `require_lockfile_for_alias`).
pub fn resolve_gates(
    adapter_id: &str, canonical_alias: &str, op: &str, workspace_root: Option<&Path>, cache_rel_path: Option<&Path>,
) -> Result<Vec<&'static VersionGate>> {
    Ok(resolve_gate_targets(adapter_id, canonical_alias, op, workspace_root, cache_rel_path)?.into_iter().map(|(g, _)| g).collect())
}

/// Extract the first `MAJOR.MINOR[.PATCH]` semantic version from a tool's `--version` line.
/// Handles real-world dev/distribution suffixes like Chromium `21.0.0git`, Ninja `1.13.0.git`,
/// Kitware `1.11.1.git.kitware.jobserver-1`, and `1.100.1-nightly`, while ignoring 4-part
/// all-numeric tokens (e.g. IP addresses) and overflowing integers.
pub fn extract_semver(text: &str) -> Option<Semver> {
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    for raw_tok in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | ';')) {
        let tok = raw_tok.trim_start_matches('v').trim_end_matches(':');
        let core = tok.split(['-', '+']).next().unwrap_or(tok);
        let parts: Vec<&str> = core.split('.').collect();
        // Require MAJOR.MINOR and reject 4+ all-numeric dotted strings (e.g. IPv4 `1.2.3.4`).
        if parts.len() < 2 || !is_digits(parts[0]) || !is_digits(parts[1])
            || (parts.len() >= 4 && is_digits(parts[3]))
        {
            continue;
        }
        let patch_str = parts.get(2).copied().unwrap_or("0");
        let patch_len = patch_str.bytes().take_while(|b| b.is_ascii_digit()).count();
        let patch_tail = &patch_str[patch_len..];
        // Allow trailing dev marker on patch (e.g. `21.0.0git`), reject random punctuation.
        if (parts.len() >= 3 && patch_len == 0)
            || (!patch_tail.is_empty() && !patch_tail.bytes().all(|b| b.is_ascii_alphabetic()))
        {
            continue;
        }
        let Ok(major) = parts[0].parse::<u32>() else { continue };
        let Ok(minor) = parts[1].parse::<u32>() else { continue };
        let Ok(patch) = (if patch_len == 0 { Ok(0) } else { patch_str[..patch_len].parse::<u32>() }) else { continue };
        return Some([major, minor, patch]);
    }
    None
}

/// Check an already-observed `--version` output against the built-in version gate for
/// `(adapter_name, op)`. Fails closed when a gate applies and the version string is
/// unparseable or outside `[from, until)` / in `except`.
///
/// When ops declare output-detection rules (`detect_prefixes`, `detect_contains`,
/// `detect_aliases`) in `adapter.toml`, the first matching gate in declaration order is
/// enforced (so e.g. Apple clang matches before generic clang).
pub fn check_version_output(adapter_name: &str, op: &str, version_output: &str) -> Result<()> {
    let lower = adapter_name.to_ascii_lowercase();
    let Some((adapter_id, canonical)) = resolve_alias(&lower) else { return Ok(()); };
    let trimmed = version_output.trim_start();
    let manifest = builtin_manifests().get(adapter_id);
    let has_detectors = manifest.is_some_and(|m| {
        m.ops.iter().any(|g| g.op == op && (!g.detect_prefixes.is_empty() || !g.detect_contains.is_empty() || !g.detect_aliases.is_empty()))
    });
    let gates = if let (true, Some(m)) = (has_detectors, manifest) {
        m.ops.iter().find(|g| {
            g.op == op && (g.detect_prefixes.iter().any(|p| trimmed.starts_with(p))
                || g.detect_contains.iter().any(|c| trimmed.contains(c))
                || g.detect_aliases.iter().any(|a| a == canonical))
        }).into_iter().collect()
    } else {
        resolve_gates(adapter_id, canonical, op, None, None)?
    };
    if gates.is_empty() { return Ok(()); }
    // Extract version from the portion after `version ` when present (avoids matching distro
    // prefixes like `Ubuntu 24.04 clang version 17.0.6`).
    let parse_slice = trimmed.split_once("version ").map_or(trimmed, |(_, rest)| rest);
    let Some(ver) = extract_semver(parse_slice) else {
        bail!("unsupported_version: unparseable version output '{}' for adapter '{adapter_id}' op '{op}'", version_output.trim());
    };
    for gate in gates { gate.check(adapter_id, ver)?; }
    Ok(())
}

fn check_runtime_gate_with(
    adapter_name: &str, op: &str, workspace_root: &Path, cache_rel_path: Option<&Path>,
    mut probe: impl FnMut(&str, &Path) -> Option<String>,
) -> Result<()> {
    let lower = adapter_name.to_ascii_lowercase();
    let Some((adapter_id, canonical)) = resolve_alias(&lower) else { return Ok(()); };
    for (gate, probe_dirs) in resolve_gate_targets(adapter_id, canonical, op, Some(workspace_root), cache_rel_path)? {
        for dir in probe_dirs {
            let Some(raw) = probe(&gate.program, &dir) else {
                bail!("unsupported_version: failed to probe '{}' version for adapter '{adapter_id}' op '{op}'", gate.program);
            };
            let Some(ver) = extract_semver(&raw) else {
                bail!("unsupported_version: unparseable '{}' version '{}' for adapter '{adapter_id}' op '{op}'", gate.program, raw.trim());
            };
            gate.check(adapter_id, ver)?;
        }
    }
    Ok(())
}

/// Runtime enforcement of `adapter.toml` version gates: probes the workspace's tool
/// version for `(adapter_name, op)` and fails closed if probing fails, returns an
/// unparseable version, or falls outside `[from, until)` / hits `except`.
pub fn check_runtime_gate(adapter_name: &str, op: &str, workspace_root: &Path, cache_rel_path: Option<&Path>) -> Result<()> {
    check_runtime_gate_with(adapter_name, op, workspace_root, cache_rel_path, super::workspace_version)
}

fn fmt_ver(v: Semver) -> String {
    format!("{}.{}.{}", v[0], v[1], v[2])
}

/// Render `v2/SUPPORTED_ADAPTERS.md` deterministically from the sharded adapter hierarchy.
pub fn render_supported_markdown(adapters: &[ResolvedAdapter]) -> String {
    let mut out = String::from(concat!(
        "<!-- GENERATED from v2/crates/layr-cache/src/adapters/*/adapter.toml — do not edit by hand. -->\n",
        "<!-- Update with: UPDATE_EXPECT=1 cargo test --manifest-path v2/Cargo.toml -p layr-cache adapters::registry -->\n\n",
        "# Supported Layr v2 Build-Cache Adapters\n\n",
        "Directory hierarchy under `v2/crates/layr-cache/src/adapters/<id>/` is the single source of truth.\n",
        "Version bounds: `from` is inclusive (`>=`), `until` is exclusive (`<`), `except` lists exact denied versions.\n\n",
        "| Adapter | Aliases | Operation | Program | From | Until | Except | L0 Format Corpus |\n",
        "|---|---|---|---|---|---|---|---|\n",
    ));
    for a in adapters {
        let aliases = a.aliases.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ");
        let formats = if a.formats.is_empty() { "—".to_string() } else {
            a.formats.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")
        };
        for op in &a.ops {
            let until = op.until.map(fmt_ver).unwrap_or_else(|| "—".to_string());
            let except = if op.except.is_empty() { "—".to_string() } else {
                op.except.iter().copied().map(fmt_ver).collect::<Vec<_>>().join(", ")
            };
            out.push_str(&format!(
                "| `{}` ({}) | {} | `{}` | `{}` | `{}` | {} | {} | {} |\n",
                a.id, a.display, aliases, op.op, op.program, fmt_ver(op.from), until, except, formats,
            ));
        }
    }
    out
}

/// Render `v2/adapters.json` (consumed by `.github/workflows/canary-v2.yml` via `jq`/`fromJSON`).
pub fn render_adapters_json(adapters: &[ResolvedAdapter]) -> Result<String> {
    let mut floor_semvers: BTreeMap<String, Semver> = BTreeMap::new();
    let mut floor_by_op: BTreeMap<String, String> = BTreeMap::new();
    for a in adapters {
        for op in &a.ops {
            floor_semvers
                .entry(op.program.clone())
                .and_modify(|cur| *cur = (*cur).min(op.from))
                .or_insert(op.from);
            floor_by_op.insert(format!("{}:{}:{}", a.id, op.op, op.program), fmt_ver(op.from));
        }
    }
    let floor_tools: BTreeMap<String, String> =
        floor_semvers.into_iter().map(|(k, v)| (k, fmt_ver(v))).collect();
    let payload = serde_json::json!({
        "generated_from": "v2/crates/layr-cache/src/adapters/*/adapter.toml",
        "floor": floor_tools,
        "floor_by_op": floor_by_op,
        "adapters": adapters,
    });
    Ok(format!("{}\n", serde_json::to_string_pretty(&payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{RelocateContext, adapter_for_name};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const NODE_CORPUS_LOCKFILE: &[u8] = b"lockfileVersion: '9.0'\npackages: {}\n";

    fn manifest_dir() -> PathBuf {
        std::env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    }

    fn adapters_src_dir() -> PathBuf {
        manifest_dir().join("src/adapters")
    }

    fn v2_root() -> PathBuf {
        manifest_dir()
            .parent()
            .and_then(Path::parent)
            .expect("v2 root")
            .to_path_buf()
    }

    fn sync_file(path: &Path, expected: &str) {
        if std::env::var("UPDATE_EXPECT").ok().as_deref() == Some("1") {
            let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
            if let Err(e) = fs::write(&tmp, expected).and_then(|()| fs::rename(&tmp, path)) {
                let _ = fs::remove_file(&tmp);
                panic!("write {}: {e}", path.display());
            }
            return;
        }
        let actual = fs::read_to_string(path).unwrap_or_else(|e| {
            panic!(
                "missing generated file {} ({e}); run with UPDATE_EXPECT=1",
                path.display()
            )
        });
        assert_eq!(
            actual, expected,
            "{} is out of sync with src/adapters/*/adapter.toml (run with UPDATE_EXPECT=1)",
            path.display()
        );
    }

    fn audit_fixture_tree(dir: &Path) -> usize {
        let root_meta = fs::symlink_metadata(dir).unwrap();
        assert!(
            !root_meta.file_type().is_symlink() && root_meta.is_dir(),
            "L0 format corpus root must be a real directory (not symlink): {}",
            dir.display()
        );
        let mut regular_files = 0usize;
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(
                !meta.file_type().is_symlink(),
                "L0 format corpus must not commit symlinks: {}",
                path.display()
            );
            if meta.is_dir() {
                let sub_files = audit_fixture_tree(&path);
                assert!(
                    sub_files >= 1,
                    "L0 format corpus must not contain empty nested directory: {}",
                    path.display()
                );
                regular_files += sub_files;
            } else if meta.is_file() {
                regular_files += 1;
            }
        }
        regular_files
    }

    fn collect_text_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                collect_text_files(&path, out);
            } else if meta.is_file() {
                out.push(path);
            }
        }
    }

    #[test]
    fn adapter_directories_match_registry_aliases_and_reject_redundant_fields() {
        let dir = adapters_src_dir();
        let all = load_all_from_dir(&dir).unwrap();
        let ids: Vec<&str> = all.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ADAPTER_FOLDERS, "src/adapters/*/ folders must match ADAPTER_FOLDERS");

        // Embedded manifests must match on-disk adapter.toml verbatim, with zero duplicate aliases,
        // and every alias must dispatch to the exact adapter owning its folder.
        let embedded = builtin_manifests();
        assert_eq!(embedded.len(), all.len());
        let mut seen_aliases = BTreeSet::new();
        for a in &all {
            let disk_manifest: AdapterManifest =
                toml::from_str(&fs::read_to_string(dir.join(&a.id).join("adapter.toml")).unwrap())
                    .unwrap();
            let emb = embedded
                .get(a.id.as_str())
                .unwrap_or_else(|| panic!("missing embedded {}", a.id));
            assert_eq!(emb, &disk_manifest, "embedded manifest drifted from disk for {}", a.id);

            let expected_name = match a.id.as_str() {
                "cargo" => Some("cargo"),
                "node" => Some("npm"),
                "ninja" => Some("ninja"),
                "exec" => None, // ExecutableAdapter::name() returns the alias itself
                other => panic!("unexpected adapter folder '{other}'"),
            };
            for alias in &a.aliases {
                assert!(
                    seen_aliases.insert(alias.clone()),
                    "duplicate alias '{alias}' in adapters/{}/adapter.toml",
                    a.id
                );
                let resolved = adapter_for_name(alias);
                if let Some(exp) = expected_name {
                    assert_eq!(
                        resolved.name(),
                        exp,
                        "alias '{alias}' in adapters/{} dispatched to '{}', expected '{exp}'",
                        a.id,
                        resolved.name()
                    );
                } else {
                    assert_eq!(
                        resolved.name(),
                        alias.as_str(),
                        "exec alias '{alias}' dispatched to '{}'",
                        resolved.name()
                    );
                }
            }
        }
        assert_eq!(adapter_for_name("totally-unknown-tool").name(), "none");

        // Redundant fields (`id`, `formats_dir`) must be rejected by deny_unknown_fields.
        let bad = "id = \"cargo\"\ndisplay = \"x\"\naliases = []\ncanary_channel = \"x\"\nparses_formats = false\nops = []\n";
        assert!(toml::from_str::<AdapterManifest>(bad).is_err());
    }

    #[test]
    fn version_gate_boundaries_and_runtime_checks_are_exact() {
        let all = load_all_from_dir(&adapters_src_dir()).unwrap();
        for a in &all {
            for op in &a.ops {
                assert!(op.admits(op.from), "{}/{} must admit from {:?}", a.id, op.op, op.from);
                let below = if op.from[2] > 0 {
                    [op.from[0], op.from[1], op.from[2] - 1]
                } else if op.from[1] > 0 {
                    [op.from[0], op.from[1] - 1, 99]
                } else {
                    [op.from[0].saturating_sub(1), 99, 99]
                };
                if below < op.from {
                    assert!(!op.admits(below), "{}/{} must deny below {:?}", a.id, op.op, below);
                }
                for &ex in &op.except {
                    assert!(!op.admits(ex), "{}/{} must deny except {:?}", a.id, op.op, ex);
                }
                if let Some(u) = op.until {
                    assert!(!op.admits(u), "{}/{} must deny until {:?}", a.id, op.op, u);
                }
            }
        }

        // Semver extraction across real tool formats (including Chromium/Kitware dev versions)
        assert_eq!(extract_semver("cargo 1.85.0 (d73d2caf9 2024-12-31)"), Some([1, 85, 0]));
        assert_eq!(extract_semver("rustc 1.100.1-nightly (abc)"), Some([1, 100, 1]));
        assert_eq!(extract_semver("12.16.1"), Some([12, 16, 1]));
        assert_eq!(extract_semver("Ubuntu clang version 18.1.3 (1ubuntu1)"), Some([18, 1, 3]));
        assert_eq!(
            extract_semver("clang version 21.0.0git (https://chromium.googlesource.com/a/external/github.com/llvm/llvm-project)"),
            Some([21, 0, 0])
        );
        assert_eq!(extract_semver("1.13.0.git"), Some([1, 13, 0]));
        assert_eq!(extract_semver("1.11.1.git.kitware.jobserver-1"), Some([1, 11, 1]));
        assert_eq!(extract_semver("prefix 4294967296.0.0 real 1.12.0"), Some([1, 12, 0]));
        assert_eq!(extract_semver("clang version 18.0.4294967296"), None);
        assert_eq!(extract_semver("ip 10.0.0.1 none"), None);
        assert_eq!(extract_semver("opaque-test-shim"), None);

        // Runtime output gating: cargo relocate >= 1.85.0, sweep >= 1.100.0
        assert!(check_version_output("cargo", "relocate", "cargo 1.85.0 (abc)").is_ok());
        assert!(check_version_output("rust", "relocate", "cargo 1.84.9 (abc)").is_err());
        assert!(check_version_output("cargo", "relocate", "cargo 1.84.9 (abc)").is_err());
        assert!(check_version_output("cargo", "sweep", "cargo 1.99.0 (abc)").is_err());
        assert!(check_version_output("cargo", "sweep", "cargo 1.100.0 (abc)").is_ok());
        // Ninja vs Siso/GN: siso and gn must NOT inherit ninja's binary gate
        assert!(check_version_output("ninja", "relocate", "1.11.1.git.kitware.jobserver-1").is_ok());
        assert!(check_version_output("ninja", "relocate", "1.10.1").is_err());
        assert!(resolve_gates("ninja", "siso", "relocate", None, None).unwrap().is_empty());
        assert!(resolve_gates("ninja", "gn", "relocate", None, None).unwrap().is_empty());
        // Node pnpm vs npm distinct gates
        assert!(check_version_output("pnpm", "relocate", "12.15.0").is_ok());
        assert!(check_version_output("pnpm", "relocate", "12.14.9").is_err());
        assert!(check_version_output("npm", "relocate", "10.5.1").is_ok());
        assert!(check_version_output("npm", "relocate", "10.5.0").is_err());
        // Exec: LLVM clang >= 18.0.0 (including cc/c++ backed by clang), Chromium 21.0.0git ok,
        // Apple clang >= 16.0.0 (from exec/adapter.toml), spoofed substring rejected, python3 ungated
        assert!(check_version_output("clang", "identity", "clang version 17.0.6").is_err());
        assert!(check_version_output("clang", "identity", "Ubuntu 24.04 clang version 17.0.6").is_err());
        assert!(check_version_output("cc", "identity", "clang version 17.0.6").is_err());
        assert!(check_version_output("clang", "identity", "clang version 17.0.6 (Apple clang compatible)").is_err());
        assert!(check_version_output("clang", "identity", "clang version 21.0.0git (chromium)").is_ok());
        assert!(check_version_output("clang", "identity", "Apple clang version 17.0.0 (clang-1700.0.13.3)").is_ok());
        assert!(check_version_output("clang", "identity", "Apple clang version 15.0.0 (clang-1500.0.40)").is_err());
        assert!(check_version_output("clang", "identity", "garbage-version").is_err());
        assert!(check_version_output("cargo", "relocate", "garbage-version").is_err());
        assert!(check_version_output("clang++", "identity", "clang version 18.0.0").is_ok());
        assert!(check_version_output("python3", "identity", "Python 3.12.4").is_ok());

        // Generic `adapter = "node"` requires workspace context and disambiguates via lockfiles;
        // explicit `npm`/`pnpm` aliases ALSO pick up co-present lockfile gates.
        assert!(resolve_gates("node", "node", "relocate", None, None).is_err());
        struct TempDir(PathBuf);
        impl TempDir {
            fn new(prefix: &str) -> Self {
                loop {
                    let p = std::env::temp_dir().join(format!("{prefix}-{:016x}", rand::random::<u64>()));
                    match fs::create_dir(&p) {
                        Ok(()) => return Self(p),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => panic!("create temp dir {}: {e}", p.display()),
                    }
                }
            }
        }
        impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

        let ws_guard = TempDir::new("layr-node-gate");
        let tmp_ws = &ws_guard.0;
        let web_dir = tmp_ws.join("web");
        fs::create_dir_all(&web_dir).unwrap();
        let web_nm = Path::new("web/node_modules");
        assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), Some(web_nm)).is_err());
        // Escaping/dangling symlink lockfiles and symlinked intermediate dirs must fail closed,
        // even when a valid ungated lockfile (`yarn.lock`) is co-present.
        #[cfg(unix)]
        {
            let out_guard = TempDir::new("layr-outside-lock");
            let outside_file = out_guard.0.join("lock");
            fs::write(&outside_file, b"{}").unwrap();
            std::os::unix::fs::symlink(&outside_file, web_dir.join("yarn.lock")).unwrap();
            assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), Some(web_nm)).is_err());
            fs::remove_file(web_dir.join("yarn.lock")).unwrap();

            fs::write(web_dir.join("yarn.lock"), b"# yarn\n").unwrap();
            std::os::unix::fs::symlink(&outside_file, web_dir.join("pnpm-lock.yaml")).unwrap();
            assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), Some(web_nm)).is_err());
            fs::remove_file(web_dir.join("pnpm-lock.yaml")).unwrap();
            fs::remove_file(web_dir.join("yarn.lock")).unwrap();

            std::os::unix::fs::symlink(&out_guard.0, tmp_ws.join("esc")).unwrap();
            fs::write(out_guard.0.join("package-lock.json"), b"{}").unwrap();
            assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), Some(Path::new("esc/node_modules"))).is_err());
            fs::remove_file(tmp_ws.join("esc")).unwrap();
        }
        // Nested subproject lockfile resolves gate AND probes tool version in the subproject dir.
        fs::write(web_dir.join("pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
        let canon_web = fs::canonicalize(&web_dir).unwrap();
        let mut probed = Vec::new();
        let err = check_runtime_gate_with("node", "relocate", tmp_ws, Some(web_nm), |prog, dir| {
            probed.push((prog.to_string(), dir.to_path_buf()));
            Some(if dir == canon_web { "9.15.0" } else { "12.15.0" }.to_string())
        }).unwrap_err();
        assert!(err.to_string().contains("unsupported_version"), "{err:#}");
        assert_eq!(probed, vec![("pnpm".to_string(), canon_web.clone())]);
        check_runtime_gate_with("node", "relocate", tmp_ws, Some(web_nm), |_, dir| {
            Some(if dir == canon_web { "12.15.0" } else { "9.15.0" }.to_string())
        }).unwrap();
        fs::remove_file(web_dir.join("pnpm-lock.yaml")).unwrap();

        // Internal symlink lockfile probes its containing directory (not only the symlink target's parent).
        #[cfg(unix)]
        {
            let shared_dir = tmp_ws.join("shared");
            let apps_web = tmp_ws.join("apps/web");
            fs::create_dir_all(&shared_dir).unwrap();
            fs::create_dir_all(&apps_web).unwrap();
            fs::write(shared_dir.join("pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
            std::os::unix::fs::symlink("../shared/pnpm-lock.yaml", tmp_ws.join("apps/pnpm-lock.yaml")).unwrap();
            let canon_apps = fs::canonicalize(tmp_ws.join("apps")).unwrap();
            let mut seen = Vec::new();
            let err = check_runtime_gate_with("node", "relocate", tmp_ws, Some(Path::new("apps/web/node_modules")), |_, dir| {
                seen.push(dir.to_path_buf());
                Some(if dir == canon_apps { "9.15.0" } else { "12.15.0" }.to_string())
            }).unwrap_err();
            assert!(err.to_string().contains("unsupported_version"), "{err:#}");
            assert!(seen.contains(&canon_apps), "expected containing dir {} in {seen:?}", canon_apps.display());
            fs::remove_dir_all(tmp_ws.join("apps")).unwrap();
            fs::remove_dir_all(&shared_dir).unwrap();
        }

        fs::write(web_dir.join("yarn.lock"), b"# yarn\n").unwrap();
        assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), Some(web_nm)).unwrap().is_empty());
        fs::remove_file(web_dir.join("yarn.lock")).unwrap();

        assert!(resolve_gates("node", "node", "relocate", Some(tmp_ws), None).is_err());
        fs::write(tmp_ws.join("pnpm-lock.yaml"), b"lockfileVersion: '9.0'\n").unwrap();
        let g_pnpm = resolve_gates("node", "node", "relocate", Some(tmp_ws), None).unwrap();
        assert_eq!(g_pnpm.len(), 1);
        assert_eq!(g_pnpm[0].program, "pnpm");
        let g_npm_with_pnpm = resolve_gates("node", "npm", "relocate", Some(tmp_ws), None).unwrap();
        assert_eq!(g_npm_with_pnpm.len(), 2);
        fs::write(tmp_ws.join("package-lock.json"), b"{}").unwrap();
        let g_both = resolve_gates("node", "node", "relocate", Some(tmp_ws), None).unwrap();
        assert_eq!(g_both.len(), 2);

        // Synthetic gate with until + except
        let g = VersionGate {
            op: "relocate".into(),
            program: "tool".into(),
            from: [2, 0, 0],
            until: Some([3, 0, 0]),
            except: vec![[2, 5, 1]],
            notes: String::new(),
            ..Default::default()
        };
        assert!(!g.admits([1, 9, 9]));
        assert!(g.admits([2, 0, 0]));
        assert!(!g.admits([2, 5, 1]));
        assert!(g.admits([2, 9, 9]));
        assert!(!g.admits([3, 0, 0]));
        assert!(g.check("demo", [2, 5, 1]).unwrap_err().to_string().contains("unsupported_version"));
    }

    #[test]
    fn l0_format_corpus_auto_discovers_and_verifies_real_postconditions() {
        let dir = adapters_src_dir();
        let all = load_all_from_dir(&dir).unwrap();
        // Verify neither `formats/` itself nor any entry inside it is a symlink.
        for a in &all {
            let fmt_dir = dir.join(&a.id).join("formats");
            let fmt_meta = fs::symlink_metadata(&fmt_dir).unwrap();
            assert!(
                !fmt_meta.file_type().is_symlink() && fmt_meta.is_dir(),
                "L0 format corpus dir must not be a symlink: {}",
                fmt_dir.display()
            );
            for entry in fs::read_dir(&fmt_dir).unwrap() {
                let entry = entry.unwrap();
                let meta = fs::symlink_metadata(entry.path()).unwrap();
                assert!(
                    !meta.file_type().is_symlink(),
                    "L0 format corpus entry must not be a symlink: {}",
                    entry.path().display()
                );
            }
        }
        for a in &all {
            assert!(!a.formats.is_empty(), "adapters/{}/formats/ must not be empty", a.id);
            if a.parses_formats {
                assert!(
                    a.formats.iter().any(|f| f == "future-unknown"),
                    "format-parsing adapter '{}' must include formats/future-unknown/",
                    a.id
                );
            }
            for &ver in &a.format_versions {
                let tag = format!("v{ver}");
                assert!(
                    a.formats.iter().any(|f| f == &tag),
                    "adapter '{}' declares format_version {ver} but lacks formats/{tag}/",
                    a.id
                );
            }

            let adapter_impl = adapter_for_name(&a.aliases[0]);
            for case in &a.formats {
                let src = dir.join(&a.id).join("formats").join(case);
                let file_count = audit_fixture_tree(&src);
                assert!(
                    file_count >= 1,
                    "L0 fixture adapters/{}/formats/{}/ must contain at least one regular file",
                    a.id,
                    case
                );

                struct CleanupDir(PathBuf);
                impl Drop for CleanupDir {
                    fn drop(&mut self) {
                        let _ = fs::remove_dir_all(&self.0);
                    }
                }
                let tmp = std::env::temp_dir().join(format!(
                    "layr-fmt-{}-{}-{}",
                    a.id,
                    case,
                    std::process::id()
                ));
                let _ = fs::remove_dir_all(&tmp);
                let _guard = CleanupDir(tmp.clone());
                let work = tmp.join("work");
                let cache = tmp.join("cache");
                fs::create_dir_all(&work).unwrap();
                layr_objects::reflink_dir_no_replace(&src, &cache).unwrap();

                const NPM_CORPUS_LOCKFILE: &str = "{\"name\":\"root\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"root\",\"version\":\"1.0.0\"},\"node_modules/demo\":{\"version\":\"1.0.0\"}}}\n";
                // Seed realistic workspace inputs per adapter so corpus tests exercise real code paths
                if a.id == "node" {
                    fs::create_dir_all(work.join("packages/app")).unwrap();
                    fs::write(work.join("packages/app/package.json"), r#"{"name":"app"}"#).unwrap();
                    if case == "npm-10" {
                        fs::write(work.join("package-lock.json"), NPM_CORPUS_LOCKFILE).unwrap();
                        #[cfg(unix)]
                        {
                            fs::create_dir_all(cache.join(".bin")).unwrap();
                            std::os::unix::fs::symlink("../demo/index.js", cache.join(".bin/demo")).unwrap();
                            std::os::unix::fs::symlink("/old/root/packages/app", cache.join("app")).unwrap();
                        }
                    } else {
                        fs::write(work.join("pnpm-lock.yaml"), NODE_CORPUS_LOCKFILE).unwrap();
                        #[cfg(unix)]
                        if case != "future-unknown" {
                            std::os::unix::fs::symlink(
                                ".pnpm/demo@1.0.0/node_modules/demo",
                                cache.join("demo"),
                            )
                            .unwrap();
                            std::os::unix::fs::symlink(
                                "/old/root/packages/app",
                                cache.join("app"),
                            )
                            .unwrap();
                        }
                    }
                }

                let ctx = RelocateContext {
                    old_root: Some(PathBuf::from("/old/root")),
                    new_root: work.clone(),
                    cache_dir: cache.clone(),
                    cache_rel_path: "cache".into(),
                    baseline_mtime: 1_700_000_000,
                };

                match (a.id.as_str(), case.as_str()) {
                    ("exec", _) => {
                        // Exec adapter's declared op is `identity`: verify checkout revision sensitivity
                        // and opaque cache preservation.
                        let rev = work.join("third_party/llvm-build/Release+Asserts/cr_build_revision");
                        fs::create_dir_all(rev.parent().unwrap()).unwrap();
                        fs::write(&rev, b"rev-1").unwrap();
                        let id1 = adapter_impl.checkout_identity("clang", &work).unwrap();
                        fs::write(&rev, b"rev-2").unwrap();
                        let id2 = adapter_impl.checkout_identity("clang", &work).unwrap();
                        assert_ne!(id1, id2, "exec adapter checkout_identity must track revision changes");
                        let rep = adapter_impl.relocate(&ctx).unwrap();
                        assert_eq!(rep.rewritten_files, 0);
                        assert!(cache.join("artifact.bin").is_file());
                    }
                    (_, "future-unknown") => {
                        let err = adapter_impl.relocate(&ctx).expect_err(&format!(
                            "adapter '{}' MUST fail closed on formats/future-unknown/",
                            a.id
                        ));
                        let msg = format!("{err:#}");
                        match a.id.as_str() {
                            "cargo" => assert!(msg.contains("corrupted Cargo fingerprint JSON"), "got: {msg}"),
                            "node" => assert!(msg.contains("lockfile stale"), "got: {msg}"),
                            "ninja" => assert!(
                                msg.contains("unsupported .ninja_deps version"),
                                "ninja future-unknown must specifically reject version, got: {msg}"
                            ),
                            _ => {}
                        }
                    }
                    ("cargo", _) => {
                        let rep = adapter_impl.relocate(&ctx).unwrap_or_else(|e| {
                            panic!("cargo failed on valid fixture formats/{case}/: {e:#}")
                        });
                        assert!(
                            rep.rewritten_files >= 2,
                            "cargo formats/{case}/ must rewrite >=2 metadata files, got {}",
                            rep.rewritten_files
                        );
                        let mut files = Vec::new();
                        collect_text_files(&cache, &mut files);
                        let new_str = work.to_string_lossy().to_string();
                        let mut saw_new_root = false;
                        for f in files {
                            let content = fs::read_to_string(&f).unwrap_or_default();
                            assert!(
                                !content.contains("/old/root"),
                                "cargo formats/{case}/ left /old/root in {}",
                                f.display()
                            );
                            if content.contains(&new_str) {
                                saw_new_root = true;
                            }
                        }
                        assert!(saw_new_root, "cargo formats/{case}/ did not write new_root into any file");
                    }
                    ("node", _) => {
                        let expected_lock = crate::adapters::NodeAdapter::compute_lockfile_hash(&work)
                            .unwrap()
                            .unwrap();
                        let recorded_lock = fs::read_to_string(cache.join(".layr-lockfile.blake3"))
                            .unwrap()
                            .trim()
                            .to_string();
                        assert_eq!(recorded_lock, expected_lock, "{case} .layr-lockfile.blake3 mismatch");
                        if case == "npm-10" {
                            // Verify corpus hidden `.package-lock.json` is valid JSON matching the installed demo package.
                            let hidden: serde_json::Value = serde_json::from_str(
                                &fs::read_to_string(cache.join(".package-lock.json")).unwrap(),
                            )
                            .expect("npm-10 .package-lock.json must be valid JSON");
                            assert_eq!(hidden["lockfileVersion"], 3);
                            assert_eq!(hidden["packages"]["node_modules/demo"]["version"], "1.0.0");
                        }
                        let rep = adapter_impl.relocate(&ctx).unwrap_or_else(|e| {
                            panic!("node failed on valid fixture formats/{case}/: {e:#}")
                        });
                        #[cfg(unix)]
                        {
                            assert!(rep.checked_files >= 2, "node must check >=2 symlinks, got {}", rep.checked_files);
                            assert!(rep.rewritten_files >= 1, "node must rewrite /old/root symlink, got {}", rep.rewritten_files);
                            let rewritten_target = fs::read_link(cache.join("app")).unwrap();
                            assert_eq!(rewritten_target, work.join("packages/app"));
                        }
                        // Negative lockfile-staleness test: mutating the workspace lockfile must fail closed.
                        let lock_file = if case == "npm-10" {
                            work.join("package-lock.json")
                        } else {
                            work.join("pnpm-lock.yaml")
                        };
                        let mut mutated = fs::read_to_string(&lock_file).unwrap();
                        mutated.push_str("\n");
                        fs::write(&lock_file, mutated).unwrap();
                        let stale_err = adapter_impl.relocate(&ctx).expect_err(&format!(
                            "node formats/{case}/ MUST reject stale lockfile after workspace mutation"
                        ));
                        assert!(
                            format!("{stale_err:#}").contains("lockfile stale"),
                            "expected lockfile stale error for {case}, got: {stale_err:#}"
                        );
                    }
                    ("ninja", _) => {
                        let deps_path = cache.join("Default/.ninja_deps");
                        let raw_deps = fs::read(&deps_path).unwrap();
                        assert!(
                            raw_deps.len() > 16,
                            "ninja formats/{case}/.ninja_deps must contain path/deps records, not just a 16-byte header"
                        );
                        if let Some(expected_ver) = case.strip_prefix('v').and_then(|s| s.parse::<u32>().ok()) {
                            let actual_ver = u32::from_le_bytes(raw_deps[12..16].try_into().unwrap());
                            assert_eq!(
                                actual_ver, expected_ver,
                                "ninja formats/{case}/.ninja_deps header version mismatch"
                            );
                        }
                        // Ensure at least one non-empty path record (bit 31 == 0, path bytes before 4-byte checksum) exists.
                        let mut pos = 16usize;
                        let mut path_records = 0usize;
                        while pos + 4 <= raw_deps.len() {
                            let hdr = u32::from_le_bytes(raw_deps[pos..pos + 4].try_into().unwrap());
                            pos += 4;
                            let size = (hdr & 0x7fff_ffff) as usize;
                            if pos + size > raw_deps.len() {
                                break;
                            }
                            if (hdr & 0x8000_0000) == 0 && size > 4 {
                                let path_slice = &raw_deps[pos..pos + size - 4];
                                if path_slice.iter().any(|&b| b != 0) {
                                    path_records += 1;
                                }
                            }
                            pos += size;
                        }
                        assert!(
                            path_records >= 1,
                            "ninja formats/{case}/.ninja_deps must include at least one non-empty path record"
                        );
                        let rep = adapter_impl.relocate(&ctx).unwrap_or_else(|e| {
                            panic!("ninja failed on valid fixture formats/{case}/: {e:#}")
                        });
                        assert!(
                            rep.checked_files >= 2,
                            "ninja formats/{case}/ must verify both build.ninja and .ninja_deps, got {}",
                            rep.checked_files
                        );
                        // Prove record parser actually scans path entries by appending a foreign absolute path.
                        let mut mutated = raw_deps;
                        let foreign = b"/old/root/src/leak.cc\0\0\0"; // 24 bytes (4-byte aligned)
                        let mut rec = Vec::new();
                        rec.extend_from_slice(&((foreign.len() + 4) as u32).to_le_bytes());
                        rec.extend_from_slice(foreign);
                        rec.extend_from_slice(&(!99u32).to_le_bytes());
                        mutated.extend_from_slice(&rec);
                        fs::write(&deps_path, mutated).unwrap();
                        let err = adapter_impl.relocate(&ctx).expect_err(
                            "ninja must reject foreign /old/root path record in .ninja_deps",
                        );
                        assert!(
                            err.to_string().contains("foreign absolute path"),
                            "expected foreign absolute path error, got: {err:#}"
                        );
                    }
                    (other, _) => panic!("unhandled adapter corpus verification for '{other}'"),
                }
                let _ = fs::remove_dir_all(&tmp);
            }
        }
    }

    #[test]
    fn supported_adapters_markdown_and_json_stay_in_sync() {
        let all = load_all_from_dir(&adapters_src_dir()).unwrap();
        let md = render_supported_markdown(&all);
        let json = render_adapters_json(&all).unwrap();
        sync_file(&v2_root().join("SUPPORTED_ADAPTERS.md"), &md);
        sync_file(&v2_root().join("adapters.json"), &json);
    }
}
