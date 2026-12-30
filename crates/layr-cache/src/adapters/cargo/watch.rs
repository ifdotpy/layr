//! Per-unit Cargo package-root proving and bounded symlink-aware watch verification.
//!
//! Each compiled Cargo unit proves its own package root directly from its 1-to-1 rustc `.d`
//! prerequisites paired with its binary dep-info `BinDepKind::Package` entries (verifying
//! `<root>/Cargo.toml` declares the exact package name, without crossing any symlink).
//! Build-script execution units (`run-build-script-*.json`) inherit their root from the linked
//! compile unit via `deps[i][3]`'s little-endian fingerprint hash (skipping `links` dependency
//! run units whose hashes belong to other packages).
//!
//! Absolute `.d` paths (external path deps, crates.io registry, git, vendored) prove their unit
//! root directly (rejecting symlinked roots, `..` in `.d`, or ambiguous same-name enclosing
//! manifests); in-repo vendored roots also require the clean repository inventory proof below.
//! Workspace-relative `.d` paths require a clean flat physical repository inventory: no symlinked
//! `Cargo.toml`, no external or skipped-dir directory symlink containing a `Cargo.toml`, no
//! manifest edge crossing a symlink or skipped directory (`.git`, `node_modules`, managed cache),
//! no directory symlink aliasing an affected package or workspace-with-refs, and a unique physical
//! package name across the repo, linked external closure, and `Cargo.lock`.
//!
//! Unproved units ALWAYS fail closed per unit on `Precalculated`, relative `RerunIfChanged`, and
//! relative `BinDepKind::Package` entries.
//!
//! Threat-model boundary: an unlinked external Cargo workspace (not reachable via any in-repo
//! manifest or symlink) or a workspace hidden inside an unreferenced `node_modules`/`.git` tree
//! sharing the same `CARGO_TARGET_DIR` is out of scope.

use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

use crate::adapters::{Stamp, normalize_prefix};
use crate::cache_common::{
    MAX_DIR_WALK_BUDGET, MAX_DIR_WALK_DEPTH, dep_matches_unbumpable, for_each_makefile_prereq, is_abs_dep_path,
    is_not_found_or_not_dir, norm_os_path, norm_slashes, push_path_components, resolve_no_symlink, trace_symlink_queue,
    walk_symlink_queue,
};
use crate::inputs::{InputFloor, lower_to, stamp_of};

use super::bin_dep::{BinDepKind, parse_cargo_binary_dep};
use super::{
    CargoDirState, CargoFileKind, cargo_workspace_rel, collect_cargo_metadata_files, index_classic_fingerprints,
    is_cargo_unit_hash, unit_dep_fingerprint_dir_with_map, unit_pkg_and_hash_from_fingerprint,
};

const MAX_REPO_SCAN_BUDGET: usize = 100_000;
const MAX_EXT_QUEUE_DIRS: usize = 512;
const MAX_ANCESTOR_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PkgRoot {
    Workspace(String),
    /// Canonical external package directory; `has_prefix_symlink` is true when a shared OS prefix
    /// with `repo_root` (e.g. macOS `/var -> /private/var`) was canonicalized, so `..` fails closed.
    External {
        dir: PathBuf,
        has_prefix_symlink: bool,
    },
}

impl PkgRoot {
    fn base_and_escape(&self, canon_root: &Path, has_parent: bool, root_is_symlinked: bool) -> (PathBuf, bool) {
        match self {
            Self::Workspace(b) => {
                (if b.is_empty() { canon_root.to_path_buf() } else { canon_root.join(b) }, root_is_symlinked && has_parent)
            }
            Self::External { dir, has_prefix_symlink } => (dir.clone(), *has_prefix_symlink && has_parent),
        }
    }
}

pub(super) struct WatchCtx<'a> {
    pub root: &'a Path,
    pub canon_root: Option<&'a Path>,
    pub root_is_symlinked: bool,
    pub canon_cache: Option<&'a Path>,
    pub ws_cache: PathBuf,
    pub canon_ws_cache: Option<PathBuf>,
    pub sibling_ws_caches: Vec<PathBuf>,
    pub new_prefix: &'a str,
    pub old_prefix: Option<&'a str>,
    pub new_norm: String,
    pub old_norm: Option<String>,
    pub ws_rel: Option<&'a str>,
    pub unbumpable: &'a [String],
}

pub(super) fn sibling_ws_caches(root: &Path, canon_root: Option<&Path>, cache_rel_path: &str) -> Vec<PathBuf> {
    let Some(canon_root) = canon_root else { return Vec::new() };
    let Ok(cfg) = layr_core::RepoConfig::load(root) else { return Vec::new() };
    let self_norm = cache_rel_path.trim_matches('/');
    cfg.caches
        .into_values()
        .filter_map(|d| {
            let rel = d.path.trim_matches('/');
            (!rel.is_empty() && rel != self_norm && layr_core::Repo::validate_workspace_rel_path(root, rel).is_ok())
                .then(|| canon_root.join(rel))
        })
        .collect()
}

impl<'a> WatchCtx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        root: &'a Path,
        canon_root: Option<&'a Path>,
        canon_cache: Option<&'a Path>,
        cache_rel_path: &str,
        new_prefix: &'a str,
        old_prefix: Option<&'a str>,
        ws_rel: Option<&'a str>,
        unbumpable: &'a [String],
    ) -> Self {
        let rel_cache = cache_rel_path.trim_matches('/');
        let canon_ws_cache = canon_root.map(|cr| {
            Path::new(rel_cache)
                .parent()
                .and_then(|p| fs::canonicalize(cr.join(p)).ok())
                .and_then(|cp| Path::new(rel_cache).file_name().map(|f| cp.join(f)))
                .unwrap_or_else(|| cr.join(rel_cache))
        });
        Self {
            root,
            canon_root,
            root_is_symlinked: canon_root != Some(root),
            canon_cache,
            ws_cache: root.join(rel_cache),
            canon_ws_cache,
            sibling_ws_caches: sibling_ws_caches(root, canon_root, cache_rel_path),
            new_prefix,
            old_prefix,
            new_norm: norm_slashes(new_prefix).into_owned(),
            old_norm: old_prefix.map(|o| norm_slashes(o).into_owned()),
            ws_rel,
            unbumpable,
        }
    }

    fn strip_ws_prefix<'b>(&self, norm: &'b str) -> Option<&'b str> {
        let strip = |pfx: &str| norm.strip_prefix(pfx).and_then(|r| r.strip_prefix('/')).map(|r| r.trim_start_matches('/'));
        strip(&self.new_norm).or_else(|| self.old_norm.as_deref().and_then(strip))
    }

    fn is_managed_cache(&self, p: &Path) -> bool {
        self.canon_cache.is_some_and(|c| p == c) || self.canon_ws_cache.as_deref().is_some_and(|c| p == c)
    }

    fn is_sibling_cache(&self, p: &Path) -> bool {
        self.sibling_ws_caches.iter().any(|c| p == c)
    }

    /// The hit reported when a path cannot be proved safe.
    fn unproved(&self) -> Option<String> {
        Some(self.unbumpable[0].clone())
    }

    fn in_managed_cache(&self, p: &Path) -> bool {
        self.is_managed_cache(p) || self.canon_cache.is_some_and(|c| p.starts_with(c))
    }
}

fn lex_norm_str(s: &str) -> String {
    let abs = s.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|&p| p != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    if abs { format!("/{}", parts.join("/")) } else { parts.join("/") }
}

fn toml_pkg_field<'v>(val: &'v toml::Value, field: &str) -> Option<&'v toml::Value> {
    val.get("package").or_else(|| val.get("project"))?.get(field)
}

fn toml_pkg_name(val: &toml::Value) -> Option<&str> {
    toml_pkg_field(val, "name")?.as_str()
}

fn has_parent_component(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

fn read_regular_toml(path: &Path) -> Result<Option<toml::Value>, ()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).map(Some).ok_or(()),
        Err(e) if is_not_found_or_not_dir(&e) => Ok(None),
        _ => Err(()),
    }
}

/// Resolve an absolute external package root without crossing any symlink below its longest
/// common prefix with `repo_root`. Returns `(canonical_dir, has_prefix_symlink)`.
fn resolve_external_no_symlink(cand: &Path, repo_root: &Path) -> Option<(PathBuf, bool)> {
    if !cand.is_absolute() || has_parent_component(cand) {
        return None;
    }
    let mut lcp = PathBuf::new();
    for (a, b) in repo_root.components().zip(cand.components()) {
        if a == b {
            lcp.push(a.as_os_str());
        } else {
            break;
        }
    }
    if lcp.as_os_str().is_empty() {
        return None;
    }
    let canon_lcp = fs::canonicalize(&lcp).ok()?;
    let tail = cand.strip_prefix(&lcp).ok()?.to_str()?;
    let resolved = resolve_no_symlink(&canon_lcp, tail).ok().flatten()?;
    Some((resolved, canon_lcp != lcp))
}

fn collect_toml_path_strings(val: &toml::Value, out: &mut Vec<String>) {
    let Some(tbl) = val.as_table() else { return };
    if let Some(p) = tbl.get("path").and_then(toml::Value::as_str) {
        out.push(p.to_owned());
    }
    for v in tbl.values() {
        if v.is_table() {
            collect_toml_path_strings(v, out);
        }
    }
}

fn in_skipped_repo_dir(p: &Path, canon_root: &Path, wctx: &WatchCtx<'_>) -> bool {
    wctx.in_managed_cache(p)
        || wctx.sibling_ws_caches.iter().any(|c| p.starts_with(c))
        || p.strip_prefix(canon_root)
            .is_ok_and(|rel| rel.components().any(|c| matches!(c, Component::Normal(s) if s == ".git" || s == "node_modules")))
}

fn ext_dir_has_manifest_or_overflow(targets: &HashSet<PathBuf>, budget: &mut usize) -> bool {
    let mut visited = HashSet::new();
    let mut stack: Vec<PathBuf> = targets.iter().cloned().collect();
    while let Some(dir) = stack.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            return true;
        };
        for entry in rd {
            *budget += 1;
            if *budget > MAX_REPO_SCAN_BUDGET {
                return true;
            }
            let Ok(entry) = entry else {
                return true;
            };
            if entry.file_name() == "Cargo.toml" {
                return true;
            }
            let Ok(ft) = entry.file_type() else {
                return true;
            };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_symlink()
                && let Ok(c) = fs::canonicalize(entry.path())
                && c.is_dir()
            {
                stack.push(c);
            }
        }
    }
    false
}

struct RepoInventory {
    pkgs: HashMap<String, Vec<PathBuf>>,
    ambiguous: HashSet<String>,
    clean: bool,
}

impl RepoInventory {
    fn scan(canon_root: &Path, ws_base: &Path, wctx: &WatchCtx<'_>, cache_dir: &Path) -> Self {
        let mut inv = Self { pkgs: HashMap::new(), ambiguous: HashSet::new(), clean: true };
        let mut manifests: Vec<(PathBuf, Option<String>, bool)> = Vec::new();
        let (mut in_repo_link_targets, mut ext_link_targets) = (HashSet::new(), HashSet::new());
        let mut glob_anchors: Vec<(PathBuf, bool)> = Vec::new();
        let (mut skipped_dirs, mut dir_links): (Vec<PathBuf>, Vec<PathBuf>) = (Vec::new(), Vec::new());
        let (mut ext_queue, mut ext_seen) = (VecDeque::new(), HashSet::new());

        let inspect_refs = |dir: &Path,
                            v: &toml::Value,
                            in_repo: bool,
                            ext_q: &mut VecDeque<PathBuf>,
                            globs: &mut Vec<(PathBuf, bool)>,
                            clean: &mut bool|
         -> bool {
            let mut refs = Vec::new();
            collect_toml_path_strings(v, &mut refs);
            if let Some(pw) = v.get("package").or_else(|| v.get("project")).and_then(|p| p.get("workspace")) {
                match pw.as_str() {
                    Some(s) => refs.push(s.to_owned()),
                    None => {
                        *clean = false;
                        return true;
                    }
                }
            }
            let ws = v.get("workspace");
            let mut has_refs = !refs.is_empty() || ws.and_then(|w| w.get("default-members")).is_some();
            if let Some(members) = ws.and_then(|w| w.get("members")) {
                has_refs = true;
                let Some(arr) = members.as_array() else {
                    *clean = false;
                    return true;
                };
                for item in arr {
                    let Some(pat) = item.as_str() else {
                        *clean = false;
                        return true;
                    };
                    if let Some((pfx, tail)) = pat.split_once(['*', '?', '[', ']', '\\']) {
                        if !in_repo
                            || is_abs_dep_path(pat)
                            || pat.contains('\\')
                            || pat.split('/').any(|s| s == ".." || (s.starts_with('.') && s.contains(['*', '?', '['])))
                        {
                            *clean = false;
                            return true;
                        }
                        let deep = tail.contains('/') || pat.contains("**");
                        match resolve_no_symlink(dir, pfx.rsplit_once('/').map_or("", |(d, _)| d)) {
                            Ok(Some(c)) if c.starts_with(canon_root) && !in_skipped_repo_dir(&c, canon_root, wctx) => {
                                globs.push((c, deep))
                            }
                            Ok(None) => {}
                            _ => {
                                *clean = false;
                                return true;
                            }
                        }
                    } else {
                        refs.push(pat.to_owned());
                    }
                }
            }
            for r in refs {
                let res = resolve_no_symlink(dir, &r)
                    .or_else(|()| resolve_external_no_symlink(Path::new(&r), wctx.root).map(|(c, _)| Some(c)).ok_or(()));
                match res {
                    Ok(Some(c)) if c.starts_with(canon_root) => {
                        if in_skipped_repo_dir(&c, canon_root, wctx) {
                            *clean = false;
                            return true;
                        }
                    }
                    Ok(Some(c)) if !wctx.in_managed_cache(&c) => ext_q.push_back(c),
                    Ok(_) => {}
                    Err(()) => {
                        *clean = false;
                        return true;
                    }
                }
            }
            has_refs
        };

        let mut stack = vec![canon_root.to_path_buf()];
        let mut budget = 0usize;
        'walk: while let Some(dir) = stack.pop() {
            if !inv.clean {
                break;
            }
            let Ok(rd) = fs::read_dir(&dir) else {
                inv.clean = false;
                break;
            };
            for entry in rd {
                budget += 1;
                if budget > MAX_REPO_SCAN_BUDGET {
                    inv.clean = false;
                    break 'walk;
                }
                let Ok(entry) = entry else {
                    inv.clean = false;
                    break 'walk;
                };
                let name = entry.file_name();
                let Ok(ft) = entry.file_type() else {
                    inv.clean = false;
                    break 'walk;
                };
                let p = entry.path();
                if ((name == ".git" || name == "node_modules") && ft.is_dir())
                    || p == cache_dir
                    || p == wctx.ws_cache
                    || wctx.is_managed_cache(&p)
                    || wctx.is_sibling_cache(&p)
                {
                    skipped_dirs.push(p);
                    continue;
                }
                if name == "Cargo.toml" {
                    if !ft.is_file() {
                        inv.clean = false;
                        break 'walk;
                    }
                    match read_regular_toml(&p) {
                        Ok(Some(v)) => {
                            let pkg = toml_pkg_name(&v).map(str::to_owned);
                            if let Some(ref name) = pkg {
                                inv.pkgs.entry(name.clone()).or_default().push(dir.clone());
                            }
                            let has_refs = inspect_refs(&dir, &v, true, &mut ext_queue, &mut glob_anchors, &mut inv.clean);
                            manifests.push((dir.clone(), pkg, has_refs));
                        }
                        _ => {
                            inv.clean = false;
                            break 'walk;
                        }
                    }
                } else if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_symlink()
                    && let Ok(canon_d) = fs::canonicalize(&p)
                    && canon_d.is_dir()
                {
                    dir_links.push(p);
                    if !wctx.in_managed_cache(&canon_d) {
                        if canon_d.starts_with(canon_root) && !in_skipped_repo_dir(&canon_d, canon_root, wctx) {
                            in_repo_link_targets.insert(canon_d);
                        } else {
                            ext_link_targets.insert(canon_d);
                        }
                    }
                }
            }
        }
        if inv.clean && !ext_link_targets.is_empty() && ext_dir_has_manifest_or_overflow(&ext_link_targets, &mut budget) {
            inv.clean = false;
        }
        if inv.clean && glob_anchors.iter().any(|(a, deep)| {
            if *deep {
                skipped_dirs.iter().chain(&dir_links).any(|p| p.starts_with(a))
            } else {
                skipped_dirs.iter().any(|sd| sd.parent() == Some(a.as_path())
                    && !matches!(sd.join("Cargo.toml").symlink_metadata(), Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)))
            }
        }) {
            inv.clean = false;
        }
        if inv.clean && !in_repo_link_targets.is_empty() {
            for (m_dir, pkg_opt, has_refs) in &manifests {
                let mut anc = Some(m_dir.as_path());
                let mut aliased = false;
                while let Some(a) = anc {
                    if in_repo_link_targets.contains(a) {
                        aliased = true;
                        break;
                    }
                    if a == canon_root {
                        break;
                    }
                    anc = a.parent();
                }
                if aliased {
                    if *has_refs {
                        inv.clean = false;
                        break;
                    }
                    if let Some(pkg) = pkg_opt {
                        inv.ambiguous.insert(pkg.clone());
                    }
                }
            }
        }
        while inv.clean
            && let Some(ext_dir) = ext_queue.pop_front()
        {
            if !ext_seen.insert(ext_dir.clone()) {
                continue;
            }
            if ext_seen.len() > MAX_EXT_QUEUE_DIRS {
                inv.clean = false;
                break;
            }
            match read_regular_toml(&ext_dir.join("Cargo.toml")) {
                Ok(Some(v)) => {
                    if let Some(pkg) = toml_pkg_name(&v) {
                        let rs = inv.pkgs.entry(pkg.to_owned()).or_default();
                        if !rs.contains(&ext_dir) {
                            rs.push(ext_dir.clone());
                        }
                    }
                    let _ = inspect_refs(&ext_dir, &v, false, &mut ext_queue, &mut glob_anchors, &mut inv.clean);
                    // Over-approximate upward workspace ownership (ignoring `exclude` is strictly sound).
                    let mut cur = ext_dir.parent();
                    for _ in 0..MAX_ANCESTOR_DEPTH {
                        let Some(anc) = cur else { break };
                        match read_regular_toml(&anc.join("Cargo.toml")) {
                            Ok(Some(av))
                                if av.get("workspace").is_some()
                                    || av
                                        .get("package")
                                        .or_else(|| av.get("project"))
                                        .and_then(|p| p.get("workspace"))
                                        .is_some() =>
                            {
                                if !anc.starts_with(canon_root) {
                                    ext_queue.push_back(anc.to_path_buf());
                                }
                            }
                            Ok(_) => {}
                            Err(()) => {
                                inv.clean = false;
                                break;
                            }
                        }
                        cur = anc.parent();
                    }
                    if cur.is_some() {
                        inv.clean = false;
                    }
                }
                Ok(None) => {}
                Err(()) => inv.clean = false,
            }
        }
        if inv.clean && !manifests.is_empty() {
            match read_regular_toml(&ws_base.join("Cargo.lock")) {
                Ok(Some(v)) => {
                    let mut counts: HashMap<String, (usize, bool)> = HashMap::new();
                    for pkg in v.get("package").and_then(toml::Value::as_array).into_iter().flatten() {
                        if let Some(name) = pkg.get("name").and_then(toml::Value::as_str) {
                            let e = counts.entry(name.to_owned()).or_insert((0, false));
                            e.0 += 1;
                            if pkg.get("source").is_none() {
                                e.1 = true;
                            }
                        }
                    }
                    for (name, (n, has_local)) in counts {
                        if n >= 2 && has_local {
                            inv.ambiguous.insert(name);
                        }
                    }
                }
                Ok(None) => {}
                Err(()) => inv.clean = false,
            }
        }
        inv
    }
}

fn pkg_root_from_canon(canon_d: PathBuf, has_prefix_symlink: bool, canon_root: &Path) -> PkgRoot {
    match canon_d.strip_prefix(canon_root) {
        Ok(rel) => PkgRoot::Workspace(norm_os_path(rel)),
        Err(_) => PkgRoot::External { dir: canon_d, has_prefix_symlink },
    }
}

const TOK_REL: u8 = 0;
const TOK_WS_ABS: u8 = 1;
const TOK_EXT_ABS: u8 = 2;

fn join_tok_pfx(space: u8, pfx: &str, rel: &str) -> String {
    if pfx.is_empty() {
        rel.to_owned()
    } else if space == TOK_EXT_ABS && pfx == "/" {
        format!("/{rel}")
    } else {
        format!("{pfx}/{rel}")
    }
}

pub(super) fn collect_cargo_unit_roots(
    wctx: &WatchCtx<'_>,
    cache_dir: &Path,
    work: &[(PathBuf, CargoFileKind)],
    fp_by_profile_hash: &HashMap<(PathBuf, String), Vec<PathBuf>>,
) -> HashMap<PathBuf, PkgRoot> {
    let Some(canon_root) = wctx.canon_root else { return HashMap::new() };
    let ws_base = wctx.ws_rel.map_or_else(|| wctx.root.to_path_buf(), |w| wctx.root.join(w));
    let canon_ws_base =
        wctx.ws_rel.map_or_else(|| Ok(Some(canon_root.to_path_buf())), |w| resolve_no_symlink(canon_root, w)).ok().flatten();
    let is_env_tok = |tok: &str| {
        let b = tok.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !matches!(b.get(2), Some(b'/' | b'\\'))
    };
    // Keep only paths per unit so `.d` files are streamed and dropped one unit at a time (bounded RSS).
    let mut unit_dep_files: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut unit_pkg_rels: HashMap<PathBuf, (String, Vec<String>, HashSet<String>)> = HashMap::new();
    let mut hash_to_unit: HashMap<(String, String), Option<PathBuf>> = HashMap::new();
    let mut run_bs_units: Vec<(PathBuf, String, PathBuf)> = Vec::new();
    for (path, kind) in work {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        match kind {
            CargoFileKind::DepInfo => {
                if let Some(unit_dir) = unit_dep_fingerprint_dir_with_map(cache_dir, path, fp_by_profile_hash) {
                    unit_dep_files.entry(unit_dir).or_default().push(path.clone());
                }
            }
            CargoFileKind::Timestamp => {
                let Some(unit_dir) = path.parent() else { continue };
                let Some((pkg, _)) = unit_pkg_and_hash_from_fingerprint(path) else { continue };
                if fname.starts_with("dep-") {
                    if let Ok(raw) = fs::read(path)
                        && let Some(entries) = parse_cargo_binary_dep(&raw)
                    {
                        let (mut rels, mut non_pkg) = (Vec::new(), HashSet::new());
                        for (k, r) in entries {
                            let Ok(s) = std::str::from_utf8(&raw[r]) else { continue };
                            if k == BinDepKind::Package {
                                rels.push(s.to_owned());
                            } else if matches!(k, BinDepKind::Absolute | BinDepKind::Workspace) {
                                let norm = norm_slashes(s).into_owned();
                                let lex = lex_norm_str(&norm);
                                if let Some(ws) = wctx.strip_ws_prefix(&norm) {
                                    non_pkg.insert(ws.to_owned());
                                }
                                if let Some(ws) = wctx.strip_ws_prefix(&lex) {
                                    non_pkg.insert(ws.to_owned());
                                }
                                if k == BinDepKind::Workspace
                                    && let Some(w) = wctx.ws_rel
                                {
                                    non_pkg.insert(format!("{w}/{norm}"));
                                    non_pkg.insert(format!("{w}/{lex}"));
                                }
                                non_pkg.insert(norm);
                                non_pkg.insert(lex);
                            }
                        }
                        unit_pkg_rels.insert(unit_dir.to_path_buf(), (pkg, rels, non_pkg));
                    }
                } else if fname.starts_with("build-script-")
                    && let Ok(raw) = fs::read_to_string(path)
                {
                    let h = raw.trim();
                    if is_cargo_unit_hash(h) {
                        hash_to_unit
                            .entry((pkg, h.to_ascii_lowercase()))
                            .and_modify(|cur| {
                                if cur.as_deref() != Some(unit_dir) {
                                    *cur = None;
                                }
                            })
                            .or_insert(Some(unit_dir.to_path_buf()));
                    }
                }
            }
            CargoFileKind::FingerprintJson if fname.starts_with("run-build-script-") => {
                if let Some(unit_dir) = path.parent()
                    && let Some((pkg, _)) = unit_pkg_and_hash_from_fingerprint(path)
                {
                    run_bs_units.push((unit_dir.to_path_buf(), pkg, path.clone()));
                }
            }
            _ => {}
        }
    }

    let mut inv: Option<RepoInventory> = None;
    let mut is_unique_pkg = |pkg: &str, canon_r: &Path| {
        let inv = inv.get_or_insert_with(|| RepoInventory::scan(canon_root, &ws_base, wctx, cache_dir));
        inv.clean && !inv.ambiguous.contains(pkg) && inv.pkgs.get(pkg).is_some_and(|rs| rs.len() == 1 && rs[0] == canon_r)
    };
    let mut manifest_names: HashMap<PathBuf, Result<Option<String>, ()>> = HashMap::new();
    let mut anc_manifests: HashMap<PathBuf, Result<Option<(PathBuf, bool, String)>, ()>> = HashMap::new();
    let mut unit_roots: HashMap<PathBuf, PkgRoot> = HashMap::new();
    let mut manifest_name = |canon_d: &Path| -> Result<Option<String>, ()> {
        manifest_names
            .entry(canon_d.to_path_buf())
            .or_insert_with(|| {
                read_regular_toml(&canon_d.join("Cargo.toml")).map(|v| v.and_then(|t| toml_pkg_name(&t).map(str::to_owned)))
            })
            .clone()
    };

    for (unit_dir, (pkg, pkg_rels, non_pkg)) in &unit_pkg_rels {
        let Some(dep_paths) = unit_dep_files.get(unit_dir) else { continue };
        let mut dep_toks = Vec::new();
        let mut read_any = false;
        for dp in dep_paths {
            if let Ok(text) = fs::read_to_string(dp) {
                read_any = true;
                for_each_makefile_prereq(&text, false, false, |tok| {
                    if !is_env_tok(tok) {
                        dep_toks.push(tok.to_owned());
                    }
                    false
                });
            }
        }
        if !read_any {
            continue;
        }
        let dep_toks = &dep_toks;
        let clean_rels: Vec<String> = pkg_rels
            .iter()
            .filter(|r| !r.is_empty() && !Path::new(r).is_absolute() && !has_parent_component(Path::new(r)))
            .map(|r| norm_slashes(r).into_owned())
            .collect();
        // Non-path crates (crates.io registry, git, vendored) write an empty `dep-*` file;
        // prove their root directly when every `.d` token is absolute (no `..`) and has exactly
        // one enclosing `<dir>/Cargo.toml` declaring `pkg` across all ancestors (without symlinks).
        if clean_rels.is_empty() {
            if pkg_rels.is_empty() && non_pkg.is_empty() && !dep_toks.is_empty() {
                let mut agreed: Option<(PathBuf, bool)> = None;
                let mut ok = true;
                for tok in dep_toks {
                    let norm = norm_slashes(tok);
                    let tp = Path::new(norm.as_ref());
                    if !is_abs_dep_path(tok) || has_parent_component(tp) {
                        ok = false;
                        break;
                    }
                    let mut cur = tp.parent();
                    let mut found: Option<(PathBuf, bool)> = None;
                    for _ in 0..MAX_ANCESTOR_DEPTH {
                        let Some(anc) = cur else { break };
                        let entry = anc_manifests.entry(anc.to_path_buf()).or_insert_with(|| {
                            match fs::symlink_metadata(anc.join("Cargo.toml")) {
                                Ok(m) if m.is_file() => {
                                    let resolved = if let Some(rel) = wctx.strip_ws_prefix(&norm_os_path(anc)) {
                                        resolve_no_symlink(canon_root, rel).ok().flatten().map(|c| (c, false))
                                    } else {
                                        resolve_external_no_symlink(anc, wctx.root)
                                    };
                                    let (c, sp) = resolved.ok_or(())?;
                                    Ok(manifest_name(&c)?.map(|n| (c, sp, n)))
                                }
                                Err(e) if is_not_found_or_not_dir(&e) => Ok(None),
                                _ => Err(()),
                            }
                        });
                        match entry {
                            Ok(Some((c, sp, n))) if n == pkg => {
                                if found.is_some() || wctx.in_managed_cache(c) {
                                    ok = false;
                                    break;
                                }
                                found = Some((c.clone(), *sp));
                            }
                            Ok(_) => {}
                            Err(()) => {
                                ok = false;
                                break;
                            }
                        }
                        cur = anc.parent();
                    }
                    if !ok || cur.is_some() {
                        ok = false;
                        break;
                    }
                    let Some((cr, sp)) = found else {
                        ok = false;
                        break;
                    };
                    match &mut agreed {
                        None => agreed = Some((cr, sp)),
                        Some((prev, prev_sp)) if *prev == cr => *prev_sp |= sp,
                        _ => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && let Some((canon_r, sym_pfx)) = agreed {
                    if canon_r.starts_with(canon_root) && !is_unique_pkg(pkg, &canon_r) {
                        continue;
                    }
                    unit_roots.insert(unit_dir.clone(), pkg_root_from_canon(canon_r, sym_pfx, canon_root));
                }
            }
            continue;
        }

        let mut tok_set: HashSet<(u8, String)> = HashSet::with_capacity(dep_toks.len());
        for tok in dep_toks {
            let norm = norm_slashes(tok);
            if !non_pkg.is_empty() {
                let lex = lex_norm_str(&norm);
                if non_pkg.contains(norm.as_ref())
                    || non_pkg.contains(&lex)
                    || wctx.strip_ws_prefix(&norm).is_some_and(|w| non_pkg.contains(w))
                    || wctx.strip_ws_prefix(&lex).is_some_and(|w| non_pkg.contains(w))
                {
                    continue;
                }
            }
            let entry = if let Some(ws_sub) = wctx.strip_ws_prefix(&norm) {
                (TOK_WS_ABS, ws_sub.to_owned())
            } else if is_abs_dep_path(tok) {
                (TOK_EXT_ABS, norm.into_owned())
            } else {
                (TOK_REL, norm.into_owned())
            };
            tok_set.insert(entry);
        }

        // Derive candidates once from the most selective prerequisite, then verify remaining
        // prerequisites in O(1) per candidate via `tok_set`.
        let rel0 = clean_rels.iter().max_by_key(|r| r.len()).unwrap();
        let mut cands: HashMap<PathBuf, (bool, bool, Vec<(u8, String)>)> = HashMap::new();
        for (space, tok) in &tok_set {
            let pfx = if *space == TOK_EXT_ABS {
                tok.strip_suffix(rel0.as_str()).and_then(|p| p.strip_suffix('/')).map(|p| if p.is_empty() { "/" } else { p })
            } else if tok == rel0 {
                Some("")
            } else {
                tok.strip_suffix(rel0.as_str()).and_then(|p| p.strip_suffix('/'))
            };
            let Some(pfx) = pfx else { continue };
            let resolved = match *space {
                TOK_WS_ABS => resolve_no_symlink(canon_root, pfx).ok().flatten().map(|c| (c, true, false)),
                TOK_REL => {
                    canon_ws_base.as_deref().and_then(|b| resolve_no_symlink(b, pfx).ok().flatten()).map(|c| (c, false, false))
                }
                _ => resolve_external_no_symlink(Path::new(pfx), wctx.root).map(|(c, sp)| (c, true, sp)),
            };
            if let Some((canon_r, is_abs, sym_pfx)) = resolved
                && !wctx.in_managed_cache(&canon_r)
                && manifest_name(&canon_r).ok().flatten().as_deref() == Some(pkg.as_str())
            {
                let e = cands.entry(canon_r).or_insert_with(|| (is_abs, sym_pfx, Vec::new()));
                e.0 |= is_abs;
                e.1 |= sym_pfx;
                let pair = (*space, pfx.to_owned());
                if !e.2.contains(&pair) {
                    e.2.push(pair);
                }
            }
        }
        if cands.is_empty() {
            continue;
        }
        for rel in &clean_rels {
            if std::ptr::eq(rel, rel0) {
                continue;
            }
            cands.retain(|canon_r, (is_abs, _, pfxs)| {
                let mut hit = false;
                for (space, pfx) in pfxs.iter() {
                    if tok_set.contains(&(*space, join_tok_pfx(*space, pfx, rel))) {
                        hit = true;
                        if *space != TOK_REL {
                            *is_abs = true;
                        }
                    }
                }
                if !hit && let Ok(ws_rel_p) = canon_r.strip_prefix(canon_root) {
                    let ws_pfx = norm_os_path(ws_rel_p);
                    if tok_set.contains(&(TOK_WS_ABS, join_tok_pfx(TOK_WS_ABS, &ws_pfx, rel))) {
                        hit = true;
                        *is_abs = true;
                    } else if let Some(b) = canon_ws_base.as_deref()
                        && let Ok(rp) = canon_r.strip_prefix(b)
                        && tok_set.contains(&(TOK_REL, join_tok_pfx(TOK_REL, &norm_os_path(rp), rel)))
                    {
                        hit = true;
                    }
                }
                if !hit && tok_set.contains(&(TOK_EXT_ABS, join_tok_pfx(TOK_EXT_ABS, &norm_os_path(canon_r), rel))) {
                    hit = true;
                    *is_abs = true;
                }
                hit
            });
            if cands.is_empty() {
                break;
            }
        }
        if cands.len() != 1 {
            continue;
        }
        let (canon_r, (is_abs, sym_pfx, _)) = cands.into_iter().next().unwrap();
        if !is_abs && !is_unique_pkg(pkg, &canon_r) {
            continue;
        }
        unit_roots.insert(unit_dir.clone(), pkg_root_from_canon(canon_r, sym_pfx, canon_root));
    }

    for (run_dir, pkg, json_path) in run_bs_units {
        let Ok(raw) = fs::read_to_string(&json_path) else { continue };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else { continue };
        let Some(deps) = val.get("deps").and_then(Value::as_array) else { continue };
        let mut resolved: Option<PkgRoot> = None;
        let mut ok = true;
        for dep in deps {
            let Some(arr) = dep.as_array() else { continue };
            if arr.get(1).and_then(Value::as_str).is_some_and(|n| n.starts_with("build_script_"))
                && let Some(h) = arr.get(3).and_then(Value::as_u64)
            {
                let hex = format!("{:016x}", h.swap_bytes());
                let compile_dir = match hash_to_unit.get(&(pkg.clone(), hex)) {
                    None => continue, // a `links` dependency's run unit (different package)
                    Some(None) => {
                        ok = false;
                        break;
                    }
                    Some(Some(d)) => d,
                };
                let Some(root) = unit_roots.get(compile_dir) else {
                    ok = false;
                    break;
                };
                if resolved.as_ref().is_some_and(|prev| prev != root) {
                    ok = false;
                    break;
                }
                resolved = Some(root.clone());
            }
        }
        if ok && let Some(root) = resolved {
            unit_roots.insert(run_dir, root);
        }
    }
    unit_roots
}

/// Shared bounded DFS directory walker (enforces `MAX_DIR_WALK_BUDGET` and skips the managed
/// cache root) used by both `verify_unbumpable` (`dir_symlinks_hit`) and `cargo_input_floor`
/// (`dir_escapes_scope`).
fn walk_dir_entries<T>(
    dir: &Path,
    wctx: &WatchCtx<'_>,
    walk: &mut Walk,
    on_error: impl Fn() -> T,
    mut on_symlink: impl FnMut(&Path, &std::ffi::OsStr, &mut Walk, &mut Vec<PathBuf>) -> Option<T>,
) -> Option<T> {
    if !walk.visited.insert(dir.to_path_buf()) {
        return None;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            return Some(on_error());
        };
        for entry in rd {
            walk.budget += 1;
            let (Ok(entry), true) = (entry, walk.budget <= MAX_DIR_WALK_BUDGET) else {
                return Some(on_error());
            };
            let Ok(ft) = entry.file_type() else {
                return Some(on_error());
            };
            let p = entry.path();
            if wctx.is_managed_cache(&p) {
                continue;
            }
            if ft.is_symlink() {
                if let Some(hit) = on_symlink(&d, &entry.file_name(), walk, &mut stack) {
                    return Some(hit);
                }
            } else if ft.is_dir() && walk.visited.insert(p.clone()) {
                stack.push(p);
            }
        }
    }
    None
}

/// The directories one walk has seen and the entries it has read.
#[derive(Default)]
pub(super) struct Walk {
    visited: HashSet<PathBuf>,
    budget: usize,
}

/// Hits by directory, kept across the walks of one check.
pub(super) type DirHits = HashMap<PathBuf, Option<String>>;

pub(super) fn trace_path_to_workspace(
    base: &Path,
    rel: &Path,
    wctx: &WatchCtx<'_>,
    dir_cache: &mut DirHits,
    walk: &mut Walk,
    depth: usize,
    fail_on_escape: bool,
) -> Option<String> {
    let mut queue = VecDeque::new();
    push_path_components(rel, &mut PathBuf::new(), &mut queue, false);
    trace_with_dirs(base, queue, wctx, dir_cache, walk, depth, fail_on_escape)
}

fn trace_with_dirs(
    base: &Path,
    queue: VecDeque<std::ffi::OsString>,
    wctx: &WatchCtx<'_>,
    dir_cache: &mut DirHits,
    walk: &mut Walk,
    depth: usize,
    fail_on_escape: bool,
) -> Option<String> {
    if depth > MAX_DIR_WALK_DEPTH {
        return wctx.unproved();
    }
    let Some(canon_root) = wctx.canon_root else { return wctx.unproved() };
    trace_symlink_queue(base, queue, canon_root, wctx.unbumpable, fail_on_escape, &|p| wctx.is_managed_cache(p), &mut |dir| {
        dir_symlinks_hit(dir, wctx, dir_cache, walk, depth)
    })
}

fn dir_symlinks_hit(dir: &Path, wctx: &WatchCtx<'_>, dir_cache: &mut DirHits, walk: &mut Walk, depth: usize) -> Option<String> {
    if depth == 0
        && let Some(cached) = dir_cache.get(dir)
    {
        return cached.clone();
    }
    let hit = walk_dir_entries(
        dir,
        wctx,
        walk,
        || wctx.unbumpable[0].clone(),
        |d, name, walk, _| trace_path_to_workspace(d, Path::new(name), wctx, dir_cache, walk, depth + 1, false),
    );
    if depth == 0 {
        dir_cache.insert(dir.to_path_buf(), hit.clone());
    }
    hit
}

pub(super) fn root_rel_hits(root: &PkgRoot, rel: &str, wctx: &WatchCtx<'_>, dir_cache: &mut DirHits) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return wctx.unproved() };
    let q = if rel.is_empty() { "." } else { rel };
    let has_parent = has_parent_component(Path::new(q));
    if let PkgRoot::Workspace(b) = root
        && let Some(u) = dep_matches_unbumpable(q, wctx.root, wctx.new_prefix, wctx.old_prefix, Some(b), wctx.unbumpable, false)
    {
        return Some(u.to_owned());
    }
    let (base, blocked) = root.base_and_escape(canon_root, has_parent, wctx.root_is_symlinked);
    if matches!(root, PkgRoot::External { .. }) && blocked {
        return wctx.unproved();
    }
    let fail_on_escape = matches!(root, PkgRoot::Workspace(_)) && wctx.root_is_symlinked;
    trace_path_to_workspace(&base, Path::new(q), wctx, dir_cache, &mut Walk::default(), 0, fail_on_escape)
}

pub(super) fn trace_abs_hit(p: &str, wctx: &WatchCtx<'_>, dir_cache: &mut DirHits) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return wctx.unproved() };
    let norm = norm_slashes(p);
    let mut walk = Walk::default();
    if let Some(r) = wctx.strip_ws_prefix(&norm) {
        return trace_path_to_workspace(canon_root, Path::new(r), wctx, dir_cache, &mut walk, 0, wctx.root_is_symlinked);
    }
    let (mut base, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(Path::new(p), &mut base, &mut q, true);
    if base.as_os_str().is_empty() {
        return wctx.unproved();
    }
    trace_with_dirs(&base, q, wctx, dir_cache, &mut walk, 0, false)
}

pub(super) fn fingerprint_json_hits(
    val: &Value,
    wctx: &WatchCtx<'_>,
    unit_root: Option<&PkgRoot>,
    is_run_bs: bool,
    dir_cache: &mut DirHits,
) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        // Non-path (vendored/registry) build scripts without `rerun-if-*` emit version-only
        // `Precalculated` strings on `run-build-script-*`, so run units always check the pkg dir.
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| is_run_bs || s.contains("s (")) {
            let Some(r) = unit_root else {
                return wctx.unproved();
            };
            if let Some(u) = root_rel_hits(r, ".", wctx, dir_cache) {
                return Some(u);
            }
            continue;
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            if !Path::new(p).is_absolute() {
                let Some(r) = unit_root else {
                    return wctx.unproved();
                };
                if let Some(u) = root_rel_hits(r, p, wctx, dir_cache) {
                    return Some(u);
                }
                continue;
            }
            if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, None, wctx.unbumpable, true) {
                return Some(u.to_owned());
            }
            if let Some(u) = trace_abs_hit(p, wctx, dir_cache) {
                return Some(u);
            }
        }
    }
    None
}

fn entry_stamp(path: &Path) -> Option<Stamp> {
    let own = fs::symlink_metadata(path).ok()?;
    let mut s = own.modified().ok().map(stamp_of);
    if own.is_symlink()
        && let Ok(t) = path.metadata().and_then(|m| m.modified())
    {
        lower_to(&mut s, stamp_of(t));
    }
    s
}

/// Records the inputs of each unit into one floor. A path that cannot be proved goes to `min_global`.
struct FloorRecorder<'a> {
    canon_root: &'a Path,
    wctx: &'a WatchCtx<'a>,
    escapes: HashMap<(PathBuf, Option<PathBuf>), bool>,
    floor: InputFloor,
}

impl FloorRecorder<'_> {
    /// True if `dir` (or any symlink inside it) reaches a workspace path outside `allowed_ws`,
    /// is unreadable/dangling, or overflows `MAX_DIR_WALK_BUDGET`.
    fn dir_escapes_scope(&mut self, dir: &Path, allowed_ws: Option<&Path>) -> bool {
        let key = (dir.to_path_buf(), allowed_ws.map(Path::to_path_buf));
        if let Some(&hit) = self.escapes.get(&key) {
            return hit;
        }
        let escaped = walk_dir_entries(
            dir,
            self.wctx,
            &mut Walk::default(),
            || true,
            |d, name, walk, stack| {
                let Ok(c) = fs::canonicalize(d.join(name)) else {
                    return Some(true);
                };
                if c.starts_with(self.canon_root) && !allowed_ws.is_some_and(|a| c.starts_with(a)) {
                    return Some(true);
                }
                if c.is_dir() && walk.visited.insert(c.clone()) {
                    stack.push(c);
                }
                None
            },
        )
        .unwrap_or(false);
        self.escapes.insert(key, escaped);
        escaped
    }

    fn file(&mut self, ws_rel: String, ts: Stamp, allow_dir: bool) {
        if allow_dir {
            self.floor.min_subtree(ws_rel.clone(), ts);
        }
        self.floor.min_file(ws_rel, ts);
    }

    fn resolved(&mut self, canon: &Path, ts: Stamp, allow_dir: bool) {
        let Ok(meta) = fs::symlink_metadata(canon) else {
            self.floor.min_global(ts);
            return;
        };
        if let Ok(rel) = canon.strip_prefix(self.canon_root) {
            let ws_rel = norm_os_path(rel);
            if !meta.is_dir() {
                self.file(ws_rel, ts, allow_dir);
            } else if ws_rel.is_empty() || self.dir_escapes_scope(canon, Some(canon)) {
                self.floor.min_global(ts);
            } else {
                self.floor.min_subtree(ws_rel, ts);
            }
        } else if meta.is_dir() && self.dir_escapes_scope(canon, None) {
            self.floor.min_global(ts);
        }
    }

    fn root_rel(&mut self, root: &PkgRoot, rel: &str, ts: Stamp, allow_dir: bool, fail_on_missing: bool) {
        let q = if rel.is_empty() { "." } else { rel };
        let has_parent = has_parent_component(Path::new(q));
        let (base, blocked) = root.base_and_escape(self.canon_root, has_parent, self.wctx.root_is_symlinked);
        if blocked {
            self.floor.min_global(ts);
            return;
        }
        match resolve_no_symlink(&base, q) {
            Ok(Some(c)) => self.resolved(&c, ts, allow_dir),
            Ok(None) if fail_on_missing => self.floor.min_global(ts),
            Ok(None) => {
                let norm = norm_slashes(q).into_owned();
                match root {
                    PkgRoot::Workspace(b) => {
                        let lex = lex_norm_str(&if b.is_empty() { norm } else { format!("{b}/{norm}") });
                        if lex.is_empty() {
                            self.floor.min_global(ts);
                        } else if lex != ".." && !lex.starts_with("../") {
                            self.file(lex, ts, allow_dir);
                        }
                    }
                    PkgRoot::External { dir, .. } if has_parent => {
                        let lex = lex_norm_str(&format!("{}/{norm}", norm_os_path(dir)));
                        if Path::new(&lex).starts_with(self.canon_root) {
                            self.floor.min_global(ts);
                        }
                    }
                    PkgRoot::External { .. } => {}
                }
            }
            Err(()) => self.floor.min_global(ts),
        }
    }

    fn abs(&mut self, p: &str, ts: Stamp, allow_dir: bool) {
        let norm = norm_slashes(p);
        let path = Path::new(norm.as_ref());
        if let Some(ws_sub) = self.wctx.strip_ws_prefix(&norm) {
            self.root_rel(&PkgRoot::Workspace(String::new()), ws_sub, ts, allow_dir, false);
        } else if let Some((c, _)) = resolve_external_no_symlink(path, self.wctx.root) {
            self.resolved(&c, ts, allow_dir);
        } else {
            match check_external_abs_outside_ws(path, self.canon_root) {
                Some(Some(c)) => self.resolved(&c, ts, allow_dir),
                Some(None) => {}
                None => self.floor.min_global(ts),
            }
        }
    }

    /// Check a `BinDepKind::Target` path relative to `canon_cache`. If any component is a symlink or
    /// escapes `canon_cache`, record its resolved target (or fail closed to `min_global`).
    fn target_rel(&mut self, canon_cache: Option<&Path>, p: &str, ts: Stamp) {
        let Some(canon_cache) = canon_cache else {
            self.floor.min_global(ts);
            return;
        };
        let norm = norm_slashes(p);
        let path = Path::new(norm.as_ref());
        if path.is_absolute() || is_abs_dep_path(p) {
            self.abs(p, ts, false);
            return;
        }
        let has_parent = has_parent_component(path);
        match resolve_no_symlink(canon_cache, &norm) {
            Ok(Some(c)) if c.starts_with(canon_cache) && !has_parent => {}
            Ok(Some(c)) if !has_parent || self.wctx.canon_ws_cache.as_deref() == Some(canon_cache) => {
                self.resolved(&c, ts, false)
            }
            Ok(None) if !has_parent => {}
            Ok(_) => self.floor.min_global(ts),
            Err(()) => {
                let mut q = VecDeque::new();
                push_path_components(path, &mut PathBuf::new(), &mut q, false);
                let reject =
                    |c: &Path, is_link: bool| is_link && !self.wctx.in_managed_cache(c) && c.starts_with(self.canon_root);
                match trace_path_hops(canon_cache.to_path_buf(), q, false, reject) {
                    Some(Some(c)) => self.resolved(&c, ts, false),
                    _ => self.floor.min_global(ts),
                }
            }
        }
    }
}

/// Trace a path through at most `MAX_SYMLINK_HOPS` symlink hops from `cur`; returns `None` on
/// rejection, cycle, or error, `Some(None)` on a missing leaf when `allow_missing_leaf`, else
/// `Some(Some(canon))`.
fn trace_path_hops(
    cur: PathBuf,
    q: VecDeque<std::ffi::OsString>,
    allow_missing_leaf: bool,
    reject: impl Fn(&Path, bool) -> bool,
) -> Option<Option<PathBuf>> {
    let res = walk_symlink_queue(
        cur,
        q,
        &|p| p.parent().is_none().then_some(None),
        &mut |p, _, is_link| if reject(p, is_link) { ControlFlow::Break(None) } else { ControlFlow::Continue(()) },
        &|_, at_end, _| ControlFlow::Break(if allow_missing_leaf && at_end { Some(None) } else { None }),
        &|| None,
    );
    match res {
        ControlFlow::Break(v) => v,
        ControlFlow::Continue(end) => fs::canonicalize(&end).ok().map(Some),
    }
}

fn check_external_abs_outside_ws(p: &Path, canon_root: &Path) -> Option<Option<PathBuf>> {
    let (mut cur, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(p, &mut cur, &mut q, true);
    if cur.as_os_str().is_empty() {
        return None;
    }
    match trace_path_hops(cur, q, true, |c, _| c.starts_with(canon_root))? {
        Some(c) => (!c.starts_with(canon_root)).then_some(Some(c)),
        None => Some(None),
    }
}

/// Compute a per-input comparison floor for a Cargo target directory so unchanged external crates,
/// lock files, `OUT_DIR`, and earlier-built crates do not taint recently edited and cleanly
/// rebuilt workspace crates. Any unproved, corrupt, or symlink-escaping unit fails closed into
/// `InputFloor::global`.
pub(super) fn cargo_input_floor(cache_dir: &Path, root: Option<&Path>, cache_rel_path: &str) -> Result<Option<InputFloor>> {
    let mut work = Vec::new();
    collect_cargo_metadata_files(cache_dir, CargoDirState::Root, &mut work)?;
    let (mut min_all, mut unit_invoked, mut has_units) = (None::<Stamp>, HashMap::<PathBuf, Stamp>::new(), false);
    for (path, kind) in &work {
        if matches!(kind, CargoFileKind::Ignored | CargoFileKind::StaleBuildCache) {
            continue;
        }
        if *kind == CargoFileKind::Entry && !fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
            continue;
        }
        if let Some(s) = entry_stamp(path) {
            lower_to(&mut min_all, s);
            if *kind == CargoFileKind::Entry {
                continue;
            }
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname == "invoked.timestamp"
                && let Some(parent) = path.parent()
            {
                unit_invoked.entry(parent.to_path_buf()).and_modify(|c| *c = (*c).min(s)).or_insert(s);
            }
            has_units |=
                *kind == CargoFileKind::FingerprintJson || (*kind == CargoFileKind::Timestamp && fname.starts_with("dep-"));
        }
    }
    let Some(min_all) = min_all else {
        return Ok(None);
    };
    let (Some(root), true) = (root, has_units) else {
        return Ok(Some(InputFloor::uniform(min_all)));
    };
    let Ok(canon_root) = fs::canonicalize(root) else {
        return Ok(Some(InputFloor::uniform(min_all)));
    };

    let (new_prefix, canon_prefix) = (normalize_prefix(root), normalize_prefix(&canon_root));
    let old_prefix = (canon_prefix != new_prefix).then_some(canon_prefix.as_str());
    let (canon_cache, ws_rel) = (fs::canonicalize(cache_dir).ok(), cargo_workspace_rel(root, cache_rel_path));
    let wctx = WatchCtx::new(
        root,
        Some(&canon_root),
        canon_cache.as_deref(),
        cache_rel_path,
        &new_prefix,
        old_prefix,
        ws_rel.as_deref(),
        &[],
    );
    let fp_by_profile_hash = index_classic_fingerprints(&work);
    let unit_roots = collect_cargo_unit_roots(&wctx, cache_dir, &work, &fp_by_profile_hash);
    let proven_ws_root = {
        let rel = wctx.ws_rel.unwrap_or("");
        resolve_no_symlink(&canon_root, rel)
            .ok()
            .flatten()
            .filter(|d| {
                read_regular_toml(&d.join("Cargo.toml"))
                    .ok()
                    .flatten()
                    .is_some_and(|v| v.get("workspace").is_some_and(toml::Value::is_table))
            })
            .map(|_| PkgRoot::Workspace(rel.to_owned()))
    };
    let mut rec =
        FloorRecorder { canon_root: &canon_root, wctx: &wctx, escapes: HashMap::new(), floor: InputFloor::empty(min_all) };
    let mut parsed_deps = HashSet::new();
    let base_ts = |path: &Path| {
        let own = entry_stamp(path).unwrap_or(min_all);
        path.parent().and_then(|d| unit_invoked.get(d).copied()).map_or(own, |i| own.min(i))
    };

    for (path, kind) in &work {
        if *kind != CargoFileKind::Timestamp || !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("dep-"))
        {
            continue;
        }
        let ts = base_ts(path);
        let Ok(raw) = fs::read(path) else {
            rec.floor.min_global(ts);
            continue;
        };
        let Some(entries) = parse_cargo_binary_dep(&raw) else {
            rec.floor.min_global(ts);
            continue;
        };
        parsed_deps.insert(path.clone());
        let unit_root = path.parent().and_then(|d| unit_roots.get(d));
        for (k, r) in entries {
            let Ok(p) = std::str::from_utf8(&raw[r]) else {
                rec.floor.min_global(ts);
                break;
            };
            let in_ws = k == BinDepKind::Workspace;
            if k == BinDepKind::Target {
                rec.target_rel(canon_cache.as_deref(), p, ts);
            } else if Path::new(p).is_absolute() || k == BinDepKind::Absolute {
                rec.abs(p, ts, false);
            } else if let Some(base) = if in_ws { proven_ws_root.as_ref() } else { unit_root } {
                rec.root_rel(base, p, ts, false, in_ws);
            } else {
                rec.floor.min_global(ts);
                break;
            }
        }
    }

    for (path, kind) in &work {
        if *kind != CargoFileKind::FingerprintJson {
            continue;
        }
        let ts = base_ts(path);
        let val = fs::read_to_string(path).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let Some(local) = val.as_ref().and_then(|v| v.get("local")?.as_array()) else {
            rec.floor.min_global(ts);
            continue;
        };
        let unit_root = path.parent().and_then(|d| unit_roots.get(d));
        let is_run_bs = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("run-build-script-"));
        for item in local {
            if let Some(cdi) = item.get("CheckDepInfo") {
                let dep_ok = cdi.get("dep_info").and_then(Value::as_str).is_some_and(|s| {
                    let dp = if Path::new(s).is_absolute() { PathBuf::from(s) } else { cache_dir.join(s) };
                    parsed_deps.contains(&dp)
                        || path
                            .parent()
                            .and_then(|d| Path::new(s).file_name().map(|f| d.join(f)))
                            .is_some_and(|p| parsed_deps.contains(&p))
                });
                if !dep_ok {
                    rec.floor.min_global(ts);
                }
            } else if item.get("RerunIfEnvChanged").is_some() {
                continue;
            } else if let Some(pre) = item.get("Precalculated") {
                let Some(s) = pre.as_str() else {
                    rec.floor.min_global(ts);
                    continue;
                };
                if !is_run_bs && !s.contains("s (") {
                    continue;
                }
                match unit_root {
                    Some(PkgRoot::Workspace(b))
                        if !b.is_empty() && !rec.dir_escapes_scope(&canon_root.join(b), Some(&canon_root.join(b))) =>
                    {
                        rec.floor.min_subtree(b.clone(), ts);
                    }
                    Some(PkgRoot::External { dir, .. }) if !rec.dir_escapes_scope(dir, None) => {}
                    _ => rec.floor.min_global(ts),
                }
            } else if let Some(ric) = item.get("RerunIfChanged") {
                let rts = if let Some(out_s) = ric.get("output").and_then(Value::as_str) {
                    let out_p = if Path::new(out_s).is_absolute() { PathBuf::from(out_s) } else { cache_dir.join(out_s) };
                    let Some(ot) = entry_stamp(&out_p) else {
                        rec.floor.min_global(ts);
                        continue;
                    };
                    out_p
                        .parent()
                        .and_then(|p| entry_stamp(&p.join("invoked.timestamp")))
                        .map_or(ts.min(ot), |it| ts.min(ot).min(it))
                } else {
                    ts.min(min_all)
                };
                let Some(paths) = ric.get("paths").and_then(Value::as_array) else {
                    rec.floor.min_global(rts);
                    continue;
                };
                for pv in paths {
                    let Some(p) = pv.as_str() else {
                        rec.floor.min_global(rts);
                        break;
                    };
                    if Path::new(p).is_absolute() || is_abs_dep_path(p) {
                        rec.abs(p, rts, true);
                    } else if let Some(ur) = unit_root {
                        rec.root_rel(ur, p, rts, true, false);
                    } else {
                        rec.floor.min_global(rts);
                        break;
                    }
                }
            } else {
                rec.floor.min_global(ts);
            }
        }
    }
    Ok(Some(rec.floor))
}
