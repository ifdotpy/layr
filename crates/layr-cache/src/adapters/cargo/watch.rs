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
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::adapters::{normalize_prefix, Stamp};
use crate::cache_common::{
    dep_matches_unbumpable, for_each_makefile_prereq, is_abs_dep_path, push_path_components,
    trace_symlink_queue,
};
use crate::inputs::{stamp_of, InputFloor};

use super::bin_dep::{parse_cargo_binary_dep, BinDepKind};
use super::{
    cargo_workspace_rel, collect_cargo_metadata_files, index_classic_fingerprints,
    unit_dep_fingerprint_dir_with_map, unit_pkg_and_hash_from_fingerprint, CargoFileKind, CargoWalk,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PkgRoot {
    Workspace(String),
    /// Canonical external package directory; `has_prefix_symlink` is true when a shared OS prefix
    /// with `repo_root` (e.g. macOS `/var -> /private/var`) was canonicalized, so `..` fails closed.
    External { dir: PathBuf, has_prefix_symlink: bool },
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
    cfg.caches.into_values()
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
        root: &'a Path, canon_root: Option<&'a Path>, canon_cache: Option<&'a Path>,
        cache_rel_path: &str, new_prefix: &'a str, old_prefix: Option<&'a str>,
        ws_rel: Option<&'a str>, unbumpable: &'a [String],
    ) -> Self {
        let rel_cache = cache_rel_path.trim_matches('/');
        let canon_ws_cache = canon_root.map(|cr| {
            Path::new(rel_cache).parent()
                .and_then(|p| fs::canonicalize(cr.join(p)).ok())
                .and_then(|cp| Path::new(rel_cache).file_name().map(|f| cp.join(f)))
                .unwrap_or_else(|| cr.join(rel_cache))
        });
        Self {
            root, canon_root, root_is_symlinked: canon_root != Some(root), canon_cache,
            ws_cache: root.join(rel_cache), canon_ws_cache,
            sibling_ws_caches: sibling_ws_caches(root, canon_root, cache_rel_path),
            new_prefix, old_prefix,
            new_norm: if cfg!(windows) { new_prefix.replace('\\', "/") } else { new_prefix.to_owned() },
            old_norm: old_prefix.map(|o| if cfg!(windows) { o.replace('\\', "/") } else { o.to_owned() }),
            ws_rel, unbumpable,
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

    fn in_managed_cache(&self, p: &Path) -> bool {
        self.is_managed_cache(p) || self.canon_cache.is_some_and(|c| p.starts_with(c))
    }
}

fn norm_os_path(p: &Path) -> String {
    if cfg!(windows) { p.to_string_lossy().replace('\\', "/") } else { p.to_string_lossy().into_owned() }
}

fn lex_norm_str(s: &str) -> String {
    let abs = s.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|&p| p != "..") { parts.pop(); }
                else if !abs { parts.push(".."); }
            }
            other => parts.push(other),
        }
    }
    if abs { format!("/{}", parts.join("/")) } else { parts.join("/") }
}

fn toml_pkg_name(val: &toml::Value) -> Option<&str> {
    val.get("package").or_else(|| val.get("project"))?.get("name")?.as_str()
}

fn read_regular_toml(path: &Path) -> Result<Option<toml::Value>, ()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).map(Some).ok_or(()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        _ => Err(()),
    }
}

/// Resolve `p` against canonical `base` without crossing any symlink.
/// Returns `Ok(None)` if a component does not exist, `Err(())` on any symlink or I/O error.
fn resolve_no_symlink(base: &Path, p: &str) -> Result<Option<PathBuf>, ()> {
    let mut cur = if Path::new(p).is_absolute() { PathBuf::new() } else { base.to_path_buf() };
    for c in Path::new(p).components() {
        match c {
            Component::Prefix(pr) => cur.push(pr.as_os_str()),
            Component::RootDir => cur.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !cur.as_os_str().is_empty() {
                    match fs::symlink_metadata(&cur) {
                        Ok(m) if !m.is_symlink() => {}
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
                        _ => return Err(()),
                    }
                }
                cur.pop();
            }
            Component::Normal(s) => {
                cur.push(s);
                match fs::symlink_metadata(&cur) {
                    Ok(m) if !m.is_symlink() => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
                    _ => return Err(()),
                }
            }
        }
    }
    match fs::canonicalize(&cur) {
        Ok(c) => Ok(Some(c)),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(_) => Err(()),
    }
}

/// Resolve an absolute external package root without crossing any symlink below its longest
/// common prefix with `repo_root`. Returns `(canonical_dir, has_prefix_symlink)`.
fn resolve_external_no_symlink(cand: &Path, repo_root: &Path) -> Option<(PathBuf, bool)> {
    if !cand.is_absolute() || cand.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let mut lcp = PathBuf::new();
    for (a, b) in repo_root.components().zip(cand.components()) {
        if a == b { lcp.push(a.as_os_str()); } else { break; }
    }
    if lcp.as_os_str().is_empty() { return None; }
    let canon_lcp = fs::canonicalize(&lcp).ok()?;
    let tail = cand.strip_prefix(&lcp).ok()?.to_str()?;
    let resolved = resolve_no_symlink(&canon_lcp, tail).ok().flatten()?;
    Some((resolved, canon_lcp != lcp))
}

fn collect_toml_path_strings(val: &toml::Value, out: &mut Vec<String>) {
    let Some(tbl) = val.as_table() else { return };
    if let Some(p) = tbl.get("path").and_then(toml::Value::as_str) { out.push(p.to_owned()); }
    for v in tbl.values() {
        if v.is_table() { collect_toml_path_strings(v, out); }
    }
}

fn in_skipped_repo_dir(p: &Path, canon_root: &Path, wctx: &WatchCtx<'_>) -> bool {
    wctx.in_managed_cache(p)
        || wctx.sibling_ws_caches.iter().any(|c| p.starts_with(c))
        || p.strip_prefix(canon_root).is_ok_and(|rel| {
            rel.components().any(|c| matches!(c, Component::Normal(s) if s == ".git" || s == "node_modules"))
        })
}

fn ext_dir_has_manifest_or_overflow(targets: &HashSet<PathBuf>, budget: &mut usize) -> bool {
    let mut visited = HashSet::new();
    let mut stack: Vec<PathBuf> = targets.iter().cloned().collect();
    while let Some(dir) = stack.pop() {
        if !visited.insert(dir.clone()) { continue; }
        let Ok(rd) = fs::read_dir(&dir) else { return true; };
        for entry in rd {
            *budget += 1;
            if *budget > 100_000 { return true; }
            let Ok(entry) = entry else { return true; };
            if entry.file_name() == "Cargo.toml" { return true; }
            let Ok(ft) = entry.file_type() else { return true; };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_symlink() && let Ok(c) = fs::canonicalize(entry.path()) && c.is_dir() {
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
        let mut glob_anchors: Vec<PathBuf> = Vec::new();
        let (mut ext_queue, mut ext_seen) = (VecDeque::new(), HashSet::new());

        let inspect_refs = |dir: &Path, v: &toml::Value, in_repo: bool, ext_q: &mut VecDeque<PathBuf>, globs: &mut Vec<PathBuf>, clean: &mut bool| -> bool {
            let mut refs = Vec::new();
            collect_toml_path_strings(v, &mut refs);
            if let Some(pw) = v.get("package").or_else(|| v.get("project")).and_then(|p| p.get("workspace")) {
                match pw.as_str() {
                    Some(s) => refs.push(s.to_owned()),
                    None => { *clean = false; return true; }
                }
            }
            let ws = v.get("workspace");
            let mut has_refs = !refs.is_empty() || ws.and_then(|w| w.get("default-members")).is_some();
            if let Some(members) = ws.and_then(|w| w.get("members")) {
                has_refs = true;
                let Some(arr) = members.as_array() else { *clean = false; return true; };
                for item in arr {
                    let Some(pat) = item.as_str() else { *clean = false; return true; };
                    if let Some((pfx, tail)) = pat.split_once(['*', '?', '[', ']', '\\']) {
                        if !in_repo || is_abs_dep_path(pat) || pat.contains('\\') || tail.contains('/') || pat.contains("**") {
                            *clean = false;
                            return true;
                        }
                        match resolve_no_symlink(dir, pfx.rsplit_once('/').map_or("", |(d, _)| d)) {
                            Ok(Some(c)) if c.starts_with(canon_root) && !in_skipped_repo_dir(&c, canon_root, wctx) => globs.push(c),
                            Ok(None) => {}
                            _ => { *clean = false; return true; }
                        }
                    } else {
                        refs.push(pat.to_owned());
                    }
                }
            }
            for r in refs {
                let res = resolve_no_symlink(dir, &r).or_else(|()| {
                    resolve_external_no_symlink(Path::new(&r), wctx.root).map(|(c, _)| Some(c)).ok_or(())
                });
                match res {
                    Ok(Some(c)) if c.starts_with(canon_root) => {
                        if in_skipped_repo_dir(&c, canon_root, wctx) { *clean = false; return true; }
                    }
                    Ok(Some(c)) if !wctx.in_managed_cache(&c) => ext_q.push_back(c),
                    Ok(_) => {}
                    Err(()) => { *clean = false; return true; }
                }
            }
            has_refs
        };

        let mut stack = vec![canon_root.to_path_buf()];
        let mut budget = 0usize;
        'walk: while let Some(dir) = stack.pop() {
            if !inv.clean { break; }
            let Ok(rd) = fs::read_dir(&dir) else { inv.clean = false; break; };
            for entry in rd {
                budget += 1;
                if budget > 100_000 { inv.clean = false; break 'walk; }
                let Ok(entry) = entry else { inv.clean = false; break 'walk; };
                let name = entry.file_name();
                let Ok(ft) = entry.file_type() else { inv.clean = false; break 'walk; };
                if (name == ".git" || name == "node_modules") && ft.is_dir() { continue; }
                let p = entry.path();
                if p == cache_dir || p == wctx.ws_cache || wctx.is_managed_cache(&p) || wctx.is_sibling_cache(&p) { continue; }
                if name == "Cargo.toml" {
                    if !ft.is_file() { inv.clean = false; break 'walk; }
                    match read_regular_toml(&p) {
                        Ok(Some(v)) => {
                            let pkg = toml_pkg_name(&v).map(str::to_owned);
                            if let Some(ref name) = pkg { inv.pkgs.entry(name.clone()).or_default().push(dir.clone()); }
                            let has_refs = inspect_refs(&dir, &v, true, &mut ext_queue, &mut glob_anchors, &mut inv.clean);
                            manifests.push((dir.clone(), pkg, has_refs));
                        }
                        _ => { inv.clean = false; break 'walk; }
                    }
                } else if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_symlink() && let Ok(canon_d) = fs::canonicalize(&p) && canon_d.is_dir() && !wctx.in_managed_cache(&canon_d) {
                    if canon_d.starts_with(canon_root) && !in_skipped_repo_dir(&canon_d, canon_root, wctx) {
                        in_repo_link_targets.insert(canon_d);
                    } else {
                        ext_link_targets.insert(canon_d);
                    }
                }
            }
        }
        if inv.clean && !ext_link_targets.is_empty() && ext_dir_has_manifest_or_overflow(&ext_link_targets, &mut budget) {
            inv.clean = false;
        }
        if inv.clean && glob_anchors.iter().any(|a| a.join("node_modules/Cargo.toml").exists() || a.join(".git/Cargo.toml").exists()) {
            inv.clean = false;
        }
        if inv.clean && !in_repo_link_targets.is_empty() {
            for (m_dir, pkg_opt, has_refs) in &manifests {
                let mut anc = Some(m_dir.as_path());
                let mut aliased = false;
                while let Some(a) = anc {
                    if in_repo_link_targets.contains(a) { aliased = true; break; }
                    if a == canon_root { break; }
                    anc = a.parent();
                }
                if aliased {
                    if *has_refs { inv.clean = false; break; }
                    if let Some(pkg) = pkg_opt { inv.ambiguous.insert(pkg.clone()); }
                }
            }
        }
        while inv.clean && let Some(ext_dir) = ext_queue.pop_front() {
            if !ext_seen.insert(ext_dir.clone()) { continue; }
            if ext_seen.len() > 512 { inv.clean = false; break; }
            match read_regular_toml(&ext_dir.join("Cargo.toml")) {
                Ok(Some(v)) => {
                    if let Some(pkg) = toml_pkg_name(&v) {
                        let rs = inv.pkgs.entry(pkg.to_owned()).or_default();
                        if !rs.contains(&ext_dir) { rs.push(ext_dir.clone()); }
                    }
                    let _ = inspect_refs(&ext_dir, &v, false, &mut ext_queue, &mut glob_anchors, &mut inv.clean);
                    // Over-approximate upward workspace ownership (ignoring `exclude` is strictly sound).
                    let mut cur = ext_dir.parent();
                    for _ in 0..32 {
                        let Some(anc) = cur else { break };
                        match read_regular_toml(&anc.join("Cargo.toml")) {
                            Ok(Some(av)) if av.get("workspace").is_some() || av.get("package").or_else(|| av.get("project")).and_then(|p| p.get("workspace")).is_some() => {
                                if !anc.starts_with(canon_root) { ext_queue.push_back(anc.to_path_buf()); }
                            }
                            Ok(_) => {}
                            Err(()) => { inv.clean = false; break; }
                        }
                        cur = anc.parent();
                    }
                    if cur.is_some() { inv.clean = false; }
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
                            if pkg.get("source").is_none() { e.1 = true; }
                        }
                    }
                    for (name, (n, has_local)) in counts {
                        if n >= 2 && has_local { inv.ambiguous.insert(name); }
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
    if pfx.is_empty() { rel.to_owned() }
    else if space == TOK_EXT_ABS && pfx == "/" { format!("/{rel}") }
    else { format!("{pfx}/{rel}") }
}

pub(super) fn collect_cargo_unit_roots(
    wctx: &WatchCtx<'_>,
    cache_dir: &Path,
    work: &[(PathBuf, CargoFileKind)],
    fp_by_profile_hash: &HashMap<(PathBuf, String), Option<PathBuf>>,
) -> HashMap<PathBuf, PkgRoot> {
    let Some(canon_root) = wctx.canon_root else { return HashMap::new() };
    let ws_base = wctx.ws_rel.map_or_else(|| wctx.root.to_path_buf(), |w| wctx.root.join(w));
    let canon_ws_base = wctx.ws_rel
        .map_or_else(|| Ok(Some(canon_root.to_path_buf())), |w| resolve_no_symlink(canon_root, w))
        .ok().flatten();
    let is_env_tok = |tok: &str| {
        let b = tok.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !matches!(b.get(2), Some(b'/' | b'\\'))
    };
    let mut unit_deps: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut unit_pkg_rels: HashMap<PathBuf, (String, Vec<String>, HashSet<String>)> = HashMap::new();
    let mut hash_to_unit: HashMap<(String, String), Option<PathBuf>> = HashMap::new();
    let mut run_bs_units: Vec<(PathBuf, String, PathBuf)> = Vec::new();
    for (path, kind) in work {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        match kind {
            CargoFileKind::DepInfo => {
                if let Some(unit_dir) = unit_dep_fingerprint_dir_with_map(cache_dir, path, fp_by_profile_hash)
                    && let Ok(text) = fs::read_to_string(path)
                {
                    let entry = unit_deps.entry(unit_dir).or_default();
                    for_each_makefile_prereq(&text, false, false, |tok| {
                        if !is_env_tok(tok) { entry.push(tok.to_owned()); }
                        false
                    });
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
                                let norm = if cfg!(windows) && s.contains('\\') { s.replace('\\', "/") } else { s.to_owned() };
                                let lex = lex_norm_str(&norm);
                                if let Some(ws) = wctx.strip_ws_prefix(&norm) { non_pkg.insert(ws.to_owned()); }
                                if let Some(ws) = wctx.strip_ws_prefix(&lex) { non_pkg.insert(ws.to_owned()); }
                                if k == BinDepKind::Workspace && let Some(w) = wctx.ws_rel {
                                    non_pkg.insert(format!("{w}/{norm}"));
                                    non_pkg.insert(format!("{w}/{lex}"));
                                }
                                non_pkg.insert(norm);
                                non_pkg.insert(lex);
                            }
                        }
                        unit_pkg_rels.insert(unit_dir.to_path_buf(), (pkg, rels, non_pkg));
                    }
                } else if fname.starts_with("build-script-") && let Ok(raw) = fs::read_to_string(path) {
                    let h = raw.trim();
                    if h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                        hash_to_unit.entry((pkg, h.to_ascii_lowercase()))
                            .and_modify(|cur| { if cur.as_deref() != Some(unit_dir) { *cur = None; } })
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
    let mut manifest_names: HashMap<PathBuf, Result<Option<String>, ()>> = HashMap::new();
    let mut anc_manifests: HashMap<PathBuf, Result<Option<(PathBuf, bool, String)>, ()>> = HashMap::new();
    let mut unit_roots: HashMap<PathBuf, PkgRoot> = HashMap::new();
    let mut manifest_name = |canon_d: &Path| -> Result<Option<String>, ()> {
        manifest_names.entry(canon_d.to_path_buf()).or_insert_with(|| {
            read_regular_toml(&canon_d.join("Cargo.toml")).map(|v| v.and_then(|t| toml_pkg_name(&t).map(str::to_owned)))
        }).clone()
    };

    for (unit_dir, (pkg, pkg_rels, non_pkg)) in &unit_pkg_rels {
        let Some(dep_toks) = unit_deps.get(unit_dir) else { continue };
        let clean_rels: Vec<String> = pkg_rels.iter()
            .filter(|r| !r.is_empty() && !Path::new(r).is_absolute() && !Path::new(r).components().any(|c| matches!(c, Component::ParentDir)))
            .map(|r| if cfg!(windows) { r.replace('\\', "/") } else { r.clone() })
            .collect();
        // Non-path crates (crates.io registry, git, vendored) write an empty `dep-*` file;
        // prove their root directly when every `.d` token is absolute (no `..`) and has exactly
        // one enclosing `<dir>/Cargo.toml` declaring `pkg` across all ancestors (without symlinks).
        if clean_rels.is_empty() {
            if pkg_rels.is_empty() && non_pkg.is_empty() && !dep_toks.is_empty() {
                let mut agreed: Option<(PathBuf, bool)> = None;
                let mut ok = true;
                for tok in dep_toks {
                    let norm: Cow<'_, str> = if cfg!(windows) && tok.contains('\\') { tok.replace('\\', "/").into() } else { tok.into() };
                    let tp = Path::new(norm.as_ref());
                    if !is_abs_dep_path(tok) || tp.components().any(|c| matches!(c, Component::ParentDir)) {
                        ok = false; break;
                    }
                    let mut cur = tp.parent();
                    let mut found: Option<(PathBuf, bool)> = None;
                    for _ in 0..32 {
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
                                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
                                _ => Err(()),
                            }
                        });
                        match entry {
                            Ok(Some((c, sp, n))) if n == pkg => {
                                if found.is_some() || wctx.in_managed_cache(c) { ok = false; break; }
                                found = Some((c.clone(), *sp));
                            }
                            Ok(_) => {}
                            Err(()) => { ok = false; break; }
                        }
                        cur = anc.parent();
                    }
                    if !ok || cur.is_some() { ok = false; break; }
                    let Some((cr, sp)) = found else { ok = false; break; };
                    match &mut agreed {
                        None => agreed = Some((cr, sp)),
                        Some((prev, prev_sp)) if *prev == cr => *prev_sp |= sp,
                        _ => { ok = false; break; }
                    }
                }
                if ok && let Some((canon_r, sym_pfx)) = agreed {
                    if canon_r.starts_with(canon_root) {
                        let inv = inv.get_or_insert_with(|| RepoInventory::scan(canon_root, &ws_base, wctx, cache_dir));
                        if !inv.clean || inv.ambiguous.contains(pkg) || inv.pkgs.get(pkg).is_none_or(|rs| rs.len() != 1 || rs[0] != canon_r) {
                            continue;
                        }
                    }
                    unit_roots.insert(unit_dir.clone(), pkg_root_from_canon(canon_r, sym_pfx, canon_root));
                }
            }
            continue;
        }

        let mut tok_set: HashSet<(u8, String)> = HashSet::with_capacity(dep_toks.len());
        for tok in dep_toks {
            let norm: Cow<'_, str> = if cfg!(windows) && tok.contains('\\') { tok.replace('\\', "/").into() } else { tok.into() };
            if !non_pkg.is_empty() {
                let lex = lex_norm_str(&norm);
                if non_pkg.contains(norm.as_ref()) || non_pkg.contains(&lex)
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
                TOK_REL => canon_ws_base.as_deref().and_then(|b| resolve_no_symlink(b, pfx).ok().flatten()).map(|c| (c, false, false)),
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
                if !e.2.contains(&pair) { e.2.push(pair); }
            }
        }
        if cands.is_empty() { continue; }
        for rel in &clean_rels {
            if std::ptr::eq(rel, rel0) { continue; }
            cands.retain(|canon_r, (is_abs, _, pfxs)| {
                let mut hit = false;
                for (space, pfx) in pfxs.iter() {
                    if tok_set.contains(&(*space, join_tok_pfx(*space, pfx, rel))) {
                        hit = true;
                        if *space != TOK_REL { *is_abs = true; }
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
            if cands.is_empty() { break; }
        }
        if cands.len() != 1 { continue; }
        let (canon_r, (is_abs, sym_pfx, _)) = cands.into_iter().next().unwrap();
        if !is_abs {
            let inv = inv.get_or_insert_with(|| RepoInventory::scan(canon_root, &ws_base, wctx, cache_dir));
            if !inv.clean || inv.ambiguous.contains(pkg) || inv.pkgs.get(pkg).is_none_or(|rs| rs.len() != 1 || rs[0] != canon_r) {
                continue;
            }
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
                    Some(None) => { ok = false; break; }
                    Some(Some(d)) => d,
                };
                let Some(root) = unit_roots.get(compile_dir) else { ok = false; break; };
                if resolved.as_ref().is_some_and(|prev| prev != root) { ok = false; break; }
                resolved = Some(root.clone());
            }
        }
        if ok && let Some(root) = resolved { unit_roots.insert(run_dir, root); }
    }
    unit_roots
}

pub(super) struct WalkState<'a> {
    pub dir_cache: &'a mut HashMap<PathBuf, Option<String>>,
    pub visited: HashSet<PathBuf>,
    pub budget: usize,
}

pub(super) fn trace_path_to_workspace(
    base: &Path, rel: &Path, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize, fail_on_escape: bool,
) -> Option<String> {
    let mut queue = VecDeque::new();
    push_path_components(rel, &mut PathBuf::new(), &mut queue, false);
    trace_with_dirs(base, queue, wctx, state, depth, fail_on_escape)
}

fn trace_with_dirs(
    base: &Path, queue: VecDeque<std::ffi::OsString>, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>,
    depth: usize, fail_on_escape: bool,
) -> Option<String> {
    if depth > 32 { return Some(wctx.unbumpable[0].clone()); }
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    trace_symlink_queue(base, queue, canon_root, wctx.unbumpable, fail_on_escape, &|p| wctx.is_managed_cache(p), &mut |dir| {
        dir_symlinks_hit(dir, wctx, state, depth)
    })
}

fn dir_symlinks_hit(dir: &Path, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize) -> Option<String> {
    if depth == 0 && let Some(cached) = state.dir_cache.get(dir) { return cached.clone(); }
    if !state.visited.insert(dir.to_path_buf()) { return None; }
    let (mut stack, mut hit) = (vec![dir.to_path_buf()], None);
    'walk: while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { hit = Some(wctx.unbumpable[0].clone()); break; };
        for entry in rd {
            state.budget += 1;
            if state.budget > 20_000 { hit = Some(wctx.unbumpable[0].clone()); break 'walk; }
            let Ok(entry) = entry else { hit = Some(wctx.unbumpable[0].clone()); break 'walk; };
            let Ok(ft) = entry.file_type() else { hit = Some(wctx.unbumpable[0].clone()); break 'walk; };
            let p = entry.path();
            if wctx.is_managed_cache(&p) { continue; }
            if ft.is_symlink() {
                if let Some(u) = trace_path_to_workspace(&d, Path::new(&entry.file_name()), wctx, state, depth + 1, false) {
                    hit = Some(u);
                    break 'walk;
                }
            } else if ft.is_dir() && state.visited.insert(p.clone()) {
                stack.push(p);
            }
        }
    }
    if depth == 0 { state.dir_cache.insert(dir.to_path_buf(), hit.clone()); }
    hit
}

pub(super) fn root_rel_hits(root: &PkgRoot, rel: &str, wctx: &WatchCtx<'_>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let q = if rel.is_empty() { "." } else { rel };
    let (base, fail_on_escape) = match root {
        PkgRoot::Workspace(b) => {
            if let Some(u) = dep_matches_unbumpable(q, wctx.root, wctx.new_prefix, wctx.old_prefix, Some(b), wctx.unbumpable, false) { return Some(u.to_owned()); }
            let base = if b.is_empty() { canon_root.to_path_buf() } else { canon_root.join(b) };
            (base, wctx.root_is_symlinked)
        }
        PkgRoot::External { dir, has_prefix_symlink } => {
            if *has_prefix_symlink && Path::new(q).components().any(|c| matches!(c, Component::ParentDir)) {
                return Some(wctx.unbumpable[0].clone());
            }
            (dir.clone(), false)
        }
    };
    let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
    trace_path_to_workspace(&base, Path::new(q), wctx, &mut state, 0, fail_on_escape)
}

pub(super) fn trace_abs_hit(p: &str, wctx: &WatchCtx<'_>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let norm: Cow<'_, str> = if cfg!(windows) && p.contains('\\') { p.replace('\\', "/").into() } else { p.into() };
    let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
    if let Some(r) = wctx.strip_ws_prefix(&norm) {
        return trace_path_to_workspace(canon_root, Path::new(r), wctx, &mut state, 0, wctx.root_is_symlinked);
    }
    let (mut base, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(Path::new(p), &mut base, &mut q, true);
    if base.as_os_str().is_empty() { return Some(wctx.unbumpable[0].clone()); }
    trace_with_dirs(&base, q, wctx, &mut state, 0, false)
}

pub(super) fn fingerprint_json_hits(
    val: &Value, wctx: &WatchCtx<'_>, unit_root: Option<&PkgRoot>, is_run_bs: bool, dir_cache: &mut HashMap<PathBuf, Option<String>>,
) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| is_run_bs || s.contains("s (")) {
            let Some(r) = unit_root else { return Some(wctx.unbumpable[0].clone()); };
            if let Some(u) = root_rel_hits(r, ".", wctx, dir_cache) { return Some(u); }
            continue;
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            if !Path::new(p).is_absolute() {
                let Some(r) = unit_root else { return Some(wctx.unbumpable[0].clone()); };
                if let Some(u) = root_rel_hits(r, p, wctx, dir_cache) { return Some(u); }
                continue;
            }
            if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, None, wctx.unbumpable, true) { return Some(u.to_owned()); }
            if let Some(u) = trace_abs_hit(p, wctx, dir_cache) { return Some(u); }
        }
    }
    None
}

fn entry_stamp(path: &Path) -> Option<Stamp> {
    let own = fs::symlink_metadata(path).ok()?;
    let mut s = own.modified().ok().map(stamp_of);
    if own.is_symlink() && let Ok(t) = path.metadata().and_then(|m| m.modified()) {
        s = Some(s.map_or(stamp_of(t), |cur| cur.min(stamp_of(t))));
    }
    s
}

/// True if `dir` (or any symlink inside it) reaches a workspace path outside `allowed_ws`,
/// is unreadable/dangling, or overflows the scan budget.
fn dir_escapes_scope(
    dir: &Path, allowed_ws: Option<&Path>, canon_root: &Path, wctx: &WatchCtx<'_>,
    cache: &mut HashMap<(PathBuf, Option<PathBuf>), bool>,
) -> bool {
    let key = (dir.to_path_buf(), allowed_ws.map(Path::to_path_buf));
    if let Some(&hit) = cache.get(&key) { return hit; }
    let (mut visited, mut stack, mut budget, mut escaped) = (HashSet::from([dir.to_path_buf()]), vec![dir.to_path_buf()], 0usize, false);
    'walk: while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { escaped = true; break; };
        for entry in rd {
            budget += 1;
            let (Ok(entry), true) = (entry, budget <= 20_000) else { escaped = true; break 'walk; };
            let Ok(ft) = entry.file_type() else { escaped = true; break 'walk; };
            let p = entry.path();
            if wctx.is_managed_cache(&p) { continue; }
            if ft.is_dir() {
                if visited.insert(p.clone()) { stack.push(p); }
            } else if ft.is_symlink() {
                let Ok(c) = fs::canonicalize(&p) else { escaped = true; break 'walk; };
                if c.starts_with(canon_root) && !allowed_ws.is_some_and(|a| c.starts_with(a)) {
                    escaped = true;
                    break 'walk;
                }
                if c.is_dir() && visited.insert(c.clone()) { stack.push(c); }
            }
        }
    }
    cache.insert(key, escaped);
    escaped
}

fn record_resolved_path(
    canon: &Path, ts: Stamp, allow_dir: bool, canon_root: &Path, wctx: &WatchCtx<'_>,
    dir_cache: &mut HashMap<(PathBuf, Option<PathBuf>), bool>, floor: &mut InputFloor,
) {
    let Ok(meta) = fs::symlink_metadata(canon) else { floor.min_global(ts); return; };
    if let Ok(rel) = canon.strip_prefix(canon_root) {
        let ws_rel = norm_os_path(rel);
        if meta.is_dir() {
            if ws_rel.is_empty() || dir_escapes_scope(canon, Some(canon), canon_root, wctx, dir_cache) { floor.min_global(ts); }
            else { floor.min_subtree(ws_rel, ts); }
        } else {
            floor.min_file(ws_rel.clone(), ts);
            if allow_dir { floor.min_subtree(ws_rel, ts); }
        }
    } else if meta.is_dir() && dir_escapes_scope(canon, None, canon_root, wctx, dir_cache) {
        floor.min_global(ts);
    }
}

#[allow(clippy::too_many_arguments)]
fn record_root_rel(
    root: &PkgRoot, rel: &str, ts: Stamp, allow_dir: bool, fail_on_missing: bool, canon_root: &Path, wctx: &WatchCtx<'_>,
    dir_cache: &mut HashMap<(PathBuf, Option<PathBuf>), bool>, floor: &mut InputFloor,
) {
    let q = if rel.is_empty() { "." } else { rel };
    let has_parent = Path::new(q).components().any(|c| matches!(c, Component::ParentDir));
    let (base, blocked) = match root {
        PkgRoot::Workspace(b) => (if b.is_empty() { canon_root.to_path_buf() } else { canon_root.join(b) }, wctx.root_is_symlinked && has_parent),
        PkgRoot::External { dir, has_prefix_symlink } => (dir.clone(), *has_prefix_symlink && has_parent),
    };
    if blocked { floor.min_global(ts); return; }
    match resolve_no_symlink(&base, q) {
        Ok(Some(c)) => record_resolved_path(&c, ts, allow_dir, canon_root, wctx, dir_cache, floor),
        Ok(None) if fail_on_missing => floor.min_global(ts),
        Ok(None) => {
            let norm = if cfg!(windows) && q.contains('\\') { q.replace('\\', "/") } else { q.to_owned() };
            match root {
                PkgRoot::Workspace(b) => {
                    let lex = lex_norm_str(&if b.is_empty() { norm } else { format!("{b}/{norm}") });
                    if lex != ".." && !lex.starts_with("../") {
                        if lex.is_empty() { floor.min_global(ts); }
                        else {
                            floor.min_file(lex.clone(), ts);
                            if allow_dir { floor.min_subtree(lex, ts); }
                        }
                    }
                }
                PkgRoot::External { dir, .. } if has_parent => {
                    let lex = lex_norm_str(&format!("{}/{norm}", norm_os_path(dir)));
                    if Path::new(&lex).starts_with(canon_root) { floor.min_global(ts); }
                }
                PkgRoot::External { .. } => {}
            }
        }
        Err(()) => floor.min_global(ts),
    }
}

/// Trace a path through at most 32 symlink hops from `cur`; returns `None` on rejection,
/// cycle, or error, `Some(None)` on a missing leaf when `allow_missing_leaf`, else `Some(Some(canon))`.
fn trace_path_hops(
    mut cur: PathBuf, mut q: VecDeque<std::ffi::OsString>, allow_missing_leaf: bool,
    reject: impl Fn(&Path, bool) -> bool,
) -> Option<Option<PathBuf>> {
    let mut hops = 0usize;
    while let Some(seg) = q.pop_front() {
        if seg == ".." { if !cur.pop() { return None; } } else { cur.push(&seg); }
        if reject(&cur, false) { return None; }
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_symlink() => {
                if reject(&cur, true) { return None; }
                hops += 1;
                if hops > 32 { return None; }
                let target = fs::read_link(&cur).ok()?;
                let mut next = VecDeque::new();
                if target.is_absolute() { cur.clear(); push_path_components(&target, &mut cur, &mut next, true); }
                else { cur.pop(); push_path_components(&target, &mut cur, &mut next, false); }
                while let Some(s) = next.pop_back() { q.push_front(s); }
            }
            Ok(_) => {}
            Err(e) if allow_missing_leaf && matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return q.is_empty().then_some(None),
            Err(_) => return None,
        }
    }
    Some(Some(fs::canonicalize(&cur).ok()?))
}

fn check_external_abs_outside_ws(p: &Path, canon_root: &Path) -> Option<Option<PathBuf>> {
    let (mut cur, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(p, &mut cur, &mut q, true);
    if cur.as_os_str().is_empty() { return None; }
    match trace_path_hops(cur, q, true, |c, _| c.starts_with(canon_root))? {
        Some(c) => (!c.starts_with(canon_root)).then_some(Some(c)),
        None => Some(None),
    }
}

fn record_abs_path(
    p: &str, ts: Stamp, allow_dir: bool, canon_root: &Path, wctx: &WatchCtx<'_>,
    dir_cache: &mut HashMap<(PathBuf, Option<PathBuf>), bool>, floor: &mut InputFloor,
) {
    let norm: Cow<'_, str> = if cfg!(windows) && p.contains('\\') { p.replace('\\', "/").into() } else { p.into() };
    if let Some(ws_sub) = wctx.strip_ws_prefix(&norm) {
        record_root_rel(&PkgRoot::Workspace(String::new()), ws_sub, ts, allow_dir, false, canon_root, wctx, dir_cache, floor);
    } else if let Some((c, _)) = resolve_external_no_symlink(Path::new(norm.as_ref()), wctx.root) {
        record_resolved_path(&c, ts, allow_dir, canon_root, wctx, dir_cache, floor);
    } else {
        match check_external_abs_outside_ws(Path::new(norm.as_ref()), canon_root) {
            Some(Some(c)) => record_resolved_path(&c, ts, allow_dir, canon_root, wctx, dir_cache, floor),
            Some(None) => {}
            None => floor.min_global(ts),
        }
    }
}

/// Check a `BinDepKind::Target` path relative to `canon_cache`. If any component is a symlink or
/// escapes `canon_cache`, record its resolved target (or fail closed to `min_global`).
#[allow(clippy::too_many_arguments)]
fn record_target_rel(
    canon_cache: Option<&Path>, p: &str, ts: Stamp, canon_root: &Path, wctx: &WatchCtx<'_>,
    dir_cache: &mut HashMap<(PathBuf, Option<PathBuf>), bool>, floor: &mut InputFloor,
) {
    let Some(canon_cache) = canon_cache else { floor.min_global(ts); return; };
    let norm: Cow<'_, str> = if cfg!(windows) && p.contains('\\') { p.replace('\\', "/").into() } else { p.into() };
    if Path::new(norm.as_ref()).is_absolute() || is_abs_dep_path(p) {
        record_abs_path(p, ts, false, canon_root, wctx, dir_cache, floor);
        return;
    }
    let has_parent = Path::new(norm.as_ref()).components().any(|c| matches!(c, Component::ParentDir));
    match resolve_no_symlink(canon_cache, &norm) {
        Ok(Some(c)) if c.starts_with(canon_cache) && !has_parent => {}
        Ok(Some(c)) if !has_parent || wctx.canon_ws_cache.as_deref() == Some(canon_cache) => {
            record_resolved_path(&c, ts, false, canon_root, wctx, dir_cache, floor);
        }
        Ok(Some(_)) => floor.min_global(ts),
        Ok(None) if !has_parent => {}
        Ok(None) => floor.min_global(ts),
        Err(()) => {
            let mut q = VecDeque::new();
            push_path_components(Path::new(norm.as_ref()), &mut PathBuf::new(), &mut q, false);
            let reject = |c: &Path, is_link: bool| is_link && !wctx.in_managed_cache(c) && c.starts_with(canon_root);
            match trace_path_hops(canon_cache.to_path_buf(), q, false, reject) {
                Some(Some(c)) => record_resolved_path(&c, ts, false, canon_root, wctx, dir_cache, floor),
                _ => floor.min_global(ts),
            }
        }
    }
}

/// Compute a per-input comparison floor for a Cargo target directory so unchanged external crates,
/// lock files, `OUT_DIR`, and earlier-built crates do not taint recently edited and cleanly
/// rebuilt workspace crates. Any unproved, corrupt, or symlink-escaping unit fails closed into
/// `InputFloor::global`.
pub(super) fn cargo_input_floor(
    cache_dir: &Path, root: Option<&Path>, cache_rel_path: &str,
) -> Result<Option<InputFloor>> {
    let mut work = Vec::new();
    collect_cargo_metadata_files(cache_dir, CargoWalk::default(), &mut work)?;
    let (mut min_all, mut unit_invoked, mut has_units) = (None::<Stamp>, HashMap::<PathBuf, Stamp>::new(), false);
    for (path, kind) in &work {
        if matches!(kind, CargoFileKind::Ignored | CargoFileKind::StaleBuildCache) { continue; }
        if *kind == CargoFileKind::Entry {
            if fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) && let Some(s) = entry_stamp(path) {
                min_all = Some(min_all.map_or(s, |cur| cur.min(s)));
            }
            continue;
        }
        if let Some(s) = entry_stamp(path) {
            min_all = Some(min_all.map_or(s, |cur| cur.min(s)));
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname == "invoked.timestamp" && let Some(parent) = path.parent() {
                unit_invoked.entry(parent.to_path_buf()).and_modify(|c| *c = (*c).min(s)).or_insert(s);
            }
            has_units |= *kind == CargoFileKind::FingerprintJson || (*kind == CargoFileKind::Timestamp && fname.starts_with("dep-"));
        }
    }
    let Some(min_all) = min_all else { return Ok(None); };
    let (Some(root), true) = (root, has_units) else { return Ok(Some(InputFloor::uniform(min_all))); };
    let Ok(canon_root) = fs::canonicalize(root) else { return Ok(Some(InputFloor::uniform(min_all))); };

    let (new_prefix, canon_prefix) = (normalize_prefix(root), normalize_prefix(&canon_root));
    let old_prefix = (canon_prefix != new_prefix).then_some(canon_prefix.as_str());
    let (canon_cache, ws_rel) = (fs::canonicalize(cache_dir).ok(), cargo_workspace_rel(root, cache_rel_path));
    let wctx = WatchCtx::new(root, Some(&canon_root), canon_cache.as_deref(), cache_rel_path, &new_prefix, old_prefix, ws_rel.as_deref(), &[]);
    let unit_roots = collect_cargo_unit_roots(&wctx, cache_dir, &work, &index_classic_fingerprints(&work));
    let proven_ws_root = {
        let rel = wctx.ws_rel.unwrap_or("");
        resolve_no_symlink(&canon_root, rel).ok().flatten()
            .filter(|d| read_regular_toml(&d.join("Cargo.toml")).ok().flatten().is_some_and(|v| v.get("workspace").is_some_and(toml::Value::is_table)))
            .map(|_| rel.to_owned())
    };
    let (mut floor, mut parsed_deps, mut dir_cache) = (InputFloor::empty(min_all), HashSet::new(), HashMap::new());
    let base_ts = |path: &Path| {
        let own = entry_stamp(path).unwrap_or(min_all);
        path.parent().and_then(|d| unit_invoked.get(d).copied()).map_or(own, |i| own.min(i))
    };

    for (path, kind) in &work {
        if *kind != CargoFileKind::Timestamp || !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("dep-")) { continue; }
        let ts = base_ts(path);
        let Some((raw, entries)) = fs::read(path).ok().and_then(|raw| parse_cargo_binary_dep(&raw).map(|e| (raw, e))) else {
            floor.min_global(ts);
            continue;
        };
        parsed_deps.insert(path.clone());
        let unit_root = path.parent().and_then(|d| unit_roots.get(d));
        for (k, r) in entries {
            let Ok(p) = std::str::from_utf8(&raw[r]) else { floor.min_global(ts); break; };
            if k == BinDepKind::Target {
                record_target_rel(canon_cache.as_deref(), p, ts, &canon_root, &wctx, &mut dir_cache, &mut floor);
            } else if Path::new(p).is_absolute() || k == BinDepKind::Absolute {
                record_abs_path(p, ts, false, &canon_root, &wctx, &mut dir_cache, &mut floor);
            } else if k == BinDepKind::Workspace {
                if let Some(ws) = proven_ws_root.as_deref() {
                    record_root_rel(&PkgRoot::Workspace(ws.to_owned()), p, ts, false, true, &canon_root, &wctx, &mut dir_cache, &mut floor);
                } else {
                    floor.min_global(ts);
                    break;
                }
            } else if let Some(ur) = unit_root {
                record_root_rel(ur, p, ts, false, false, &canon_root, &wctx, &mut dir_cache, &mut floor);
            } else {
                floor.min_global(ts);
                break;
            }
        }
    }

    for (path, kind) in &work {
        if *kind != CargoFileKind::FingerprintJson { continue; }
        let ts = base_ts(path);
        let Some(local) = fs::read_to_string(path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("local").and_then(Value::as_array).cloned()) else { floor.min_global(ts); continue; };
        let unit_root = path.parent().and_then(|d| unit_roots.get(d));
        let is_run_bs = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("run-build-script-"));
        for item in &local {
            if let Some(cdi) = item.get("CheckDepInfo") {
                let dep_ok = cdi.get("dep_info").and_then(Value::as_str).is_some_and(|s| {
                    let dp = if Path::new(s).is_absolute() { PathBuf::from(s) } else { cache_dir.join(s) };
                    parsed_deps.contains(&dp) || path.parent().and_then(|d| Path::new(s).file_name().map(|f| d.join(f))).is_some_and(|p| parsed_deps.contains(&p))
                });
                if !dep_ok { floor.min_global(ts); }
            } else if item.get("RerunIfEnvChanged").is_some() {
                continue;
            } else if let Some(pre) = item.get("Precalculated") {
                let Some(s) = pre.as_str() else { floor.min_global(ts); continue; };
                if !is_run_bs && !s.contains("s (") { continue; }
                match unit_root {
                    Some(PkgRoot::Workspace(b)) if !b.is_empty() && !dir_escapes_scope(&canon_root.join(b), Some(&canon_root.join(b)), &canon_root, &wctx, &mut dir_cache) => {
                        floor.min_subtree(b.clone(), ts);
                    }
                    Some(PkgRoot::External { dir, .. }) if !dir_escapes_scope(dir, None, &canon_root, &wctx, &mut dir_cache) => {}
                    _ => floor.min_global(ts),
                }
            } else if let Some(ric) = item.get("RerunIfChanged") {
                let rts = if let Some(out_s) = ric.get("output").and_then(Value::as_str) {
                    let out_p = if Path::new(out_s).is_absolute() { PathBuf::from(out_s) } else { cache_dir.join(out_s) };
                    let Some(ot) = entry_stamp(&out_p) else { floor.min_global(ts); continue; };
                    out_p.parent().and_then(|p| entry_stamp(&p.join("invoked.timestamp"))).map_or(ts.min(ot), |it| ts.min(ot).min(it))
                } else { ts.min(min_all) };
                let Some(paths) = ric.get("paths").and_then(Value::as_array) else { floor.min_global(rts); continue; };
                for pv in paths {
                    let Some(p) = pv.as_str() else { floor.min_global(rts); break; };
                    if Path::new(p).is_absolute() || is_abs_dep_path(p) { record_abs_path(p, rts, true, &canon_root, &wctx, &mut dir_cache, &mut floor); }
                    else if let Some(ur) = unit_root { record_root_rel(ur, p, rts, true, false, &canon_root, &wctx, &mut dir_cache, &mut floor); }
                    else { floor.min_global(rts); break; }
                }
            } else {
                floor.min_global(ts);
            }
        }
    }
    Ok(Some(floor))
}
