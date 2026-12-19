//! Per-unit Cargo package-root proving and bounded symlink-aware watch verification.
//!
//! Each compiled Cargo unit proves its own package root directly from its 1-to-1 rustc `.d`
//! prerequisites paired with its binary dep-info `BinDepKind::Package` entries (verifying
//! `<root>/Cargo.toml` declares the exact package name). Build-script execution units
//! (`run-build-script-*.json`) inherit their root from the linked compile unit via `deps[i][3]`'s
//! little-endian fingerprint hash. Absolute `.d` paths (external path deps, crates.io registry)
//! prove their unit root directly without any repository scan. Workspace-relative `.d` paths
//! require a clean flat physical repository inventory (no symlinked `Cargo.toml`, no directory
//! symlink aliasing/cycling over any `Cargo.toml`, no symlink-crossing manifest edge, and a
//! unique physical package name across the repo, linked external closure, and `Cargo.lock`).
//! Unproved units fail closed per unit on `Precalculated`, relative `RerunIfChanged`, and
//! `BinDepKind::Package` entries.

use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::cache_common::{
    dep_matches_unbumpable, for_each_makefile_prereq, is_abs_dep_path, push_path_components,
    trace_symlink_queue,
};

use super::bin_dep::{parse_cargo_binary_dep, BinDepKind};
use super::{split_cargo_unit_hash, unit_pkg_and_hash_from_fingerprint, CargoFileKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PkgRoot { Workspace(String), External(PathBuf) }

pub(super) struct WatchCtx<'a> {
    pub root: &'a Path,
    pub canon_root: Option<&'a Path>,
    pub canon_cache: Option<&'a Path>,
    pub ws_cache: PathBuf,
    pub canon_ws_cache: Option<PathBuf>,
    pub new_prefix: &'a str,
    pub old_prefix: Option<&'a str>,
    pub new_norm: String,
    pub old_norm: Option<String>,
    pub ws_rel: Option<&'a str>,
    pub unbumpable: &'a [String],
}

impl WatchCtx<'_> {
    fn strip_ws_prefix<'a>(&self, norm: &'a str) -> Option<&'a str> {
        let strip = |pfx: &str| norm.strip_prefix(pfx).and_then(|r| r.strip_prefix('/')).map(|r| r.trim_start_matches('/'));
        strip(&self.new_norm).or_else(|| self.old_norm.as_deref().and_then(strip))
    }

    fn is_managed_cache(&self, p: &Path) -> bool {
        self.canon_cache.is_some_and(|c| p == c) || self.canon_ws_cache.as_deref().is_some_and(|c| p == c)
    }

    fn in_managed_cache(&self, p: &Path) -> bool {
        self.is_managed_cache(p) || self.canon_cache.is_some_and(|c| p.starts_with(c))
    }
}

fn norm_os_path(p: &Path) -> String {
    if cfg!(windows) { p.to_string_lossy().replace('\\', "/") } else { p.to_string_lossy().into_owned() }
}

fn lex_join(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for c in Path::new(rel).components() {
        match c {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            Component::Normal(s) => out.push(s),
        }
    }
    out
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

fn collect_toml_path_strings(val: &toml::Value, out: &mut Vec<String>) {
    let Some(tbl) = val.as_table() else { return };
    if let Some(p) = tbl.get("path").and_then(toml::Value::as_str) { out.push(p.to_owned()); }
    for v in tbl.values() {
        if v.is_table() { collect_toml_path_strings(v, out); }
    }
}

struct RepoInventory {
    pkgs: HashMap<String, Vec<PathBuf>>,
    ambiguous: HashSet<String>,
    clean: bool,
}

impl RepoInventory {
    fn scan(canon_root: &Path, ws_base: &Path, wctx: &WatchCtx<'_>, cache_dir: &Path) -> Self {
        let mut inv = Self { pkgs: HashMap::new(), ambiguous: HashSet::new(), clean: true };
        let (mut manifest_dirs, mut in_repo_dir_links) = (Vec::new(), Vec::new());
        let (mut ext_queue, mut ext_seen) = (VecDeque::new(), HashSet::new());
        let inspect_refs = |dir: &Path, v: &toml::Value, in_repo: bool, ext_q: &mut VecDeque<PathBuf>, clean: &mut bool| {
            let mut refs = Vec::new();
            collect_toml_path_strings(v, &mut refs);
            if let Some(pw) = v.get("package").or_else(|| v.get("project")).and_then(|p| p.get("workspace")) {
                match pw.as_str() {
                    Some(s) => refs.push(s.to_owned()),
                    None => { *clean = false; return; }
                }
            }
            if let Some(members) = v.get("workspace").and_then(|w| w.get("members")) {
                let Some(arr) = members.as_array() else { *clean = false; return; };
                for item in arr {
                    let Some(pat) = item.as_str() else { *clean = false; return; };
                    if let Some((pfx, tail)) = pat.split_once(['*', '?', '[', ']', '\\']) {
                        if !in_repo || is_abs_dep_path(pat) || pat.contains('\\') || tail.contains('/') || pat.contains("**") {
                            *clean = false;
                            return;
                        }
                        match resolve_no_symlink(dir, pfx.rsplit_once('/').map_or("", |(d, _)| d)) {
                            Ok(Some(c)) if c.starts_with(canon_root) => {}
                            Ok(None) => {}
                            _ => { *clean = false; return; }
                        }
                    } else {
                        refs.push(pat.to_owned());
                    }
                }
            }
            for r in refs {
                match resolve_no_symlink(dir, &r) {
                    Ok(Some(c)) if !c.starts_with(canon_root) && !wctx.in_managed_cache(&c) => ext_q.push_back(c),
                    Ok(_) => {}
                    Err(()) => { *clean = false; return; }
                }
            }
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
                if name == ".git" || name == "node_modules" { continue; }
                let p = entry.path();
                if p == cache_dir || p == wctx.ws_cache || wctx.is_managed_cache(&p) { continue; }
                let Ok(ft) = entry.file_type() else { inv.clean = false; break 'walk; };
                if name == "Cargo.toml" {
                    if !ft.is_file() { inv.clean = false; break 'walk; }
                    match read_regular_toml(&p) {
                        Ok(Some(v)) => {
                            if let Some(pkg) = toml_pkg_name(&v) { inv.pkgs.entry(pkg.to_owned()).or_default().push(dir.clone()); }
                            manifest_dirs.push(dir.clone());
                            inspect_refs(&dir, &v, true, &mut ext_queue, &mut inv.clean);
                        }
                        _ => { inv.clean = false; break 'walk; }
                    }
                } else if ft.is_dir() {
                    stack.push(p);
                } else if ft.is_symlink() && let Ok(canon_d) = fs::canonicalize(&p) && canon_d.is_dir() && !wctx.in_managed_cache(&canon_d) {
                    if canon_d.starts_with(canon_root) {
                        in_repo_dir_links.push(canon_d);
                    } else {
                        match fs::symlink_metadata(canon_d.join("Cargo.toml")) {
                            Ok(m) if m.is_file() => ext_queue.push_back(canon_d),
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                            _ => { inv.clean = false; break 'walk; }
                        }
                    }
                }
            }
        }
        if inv.clean && in_repo_dir_links.iter().any(|link| manifest_dirs.iter().any(|m| m.starts_with(link))) {
            inv.clean = false;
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
                    inspect_refs(&ext_dir, &v, false, &mut ext_queue, &mut inv.clean);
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
                }
                Ok(None) => {}
                Err(()) => inv.clean = false,
            }
        }
        if inv.clean && !manifest_dirs.is_empty() {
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

fn pkg_root_from_canon(canon_d: PathBuf, canon_root: &Path) -> PkgRoot {
    match canon_d.strip_prefix(canon_root) {
        Ok(rel) => PkgRoot::Workspace(norm_os_path(rel)),
        Err(_) => PkgRoot::External(canon_d),
    }
}

pub(super) fn collect_cargo_unit_roots(
    wctx: &WatchCtx<'_>, cache_dir: &Path, work: &[(PathBuf, CargoFileKind)],
) -> (HashMap<PathBuf, PkgRoot>, bool) {
    let Some(canon_root) = wctx.canon_root else { return (HashMap::new(), false) };
    let ws_base = wctx.ws_rel.map_or_else(|| wctx.root.to_path_buf(), |w| wctx.root.join(w));
    let has_ws_manifest = ws_base.join("Cargo.toml").exists();
    let is_env_tok = |tok: &str| {
        let b = tok.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !matches!(b.get(2), Some(b'/' | b'\\'))
    };
    let mut fp_by_profile_hash: HashMap<(PathBuf, String), Option<PathBuf>> = HashMap::new();
    for (path, kind) in work {
        if *kind == CargoFileKind::Entry
            && let Some(parent) = path.parent()
            && parent.file_name().is_some_and(|n| n == ".fingerprint")
            && let Some(profile) = parent.parent()
            && let Some((_, h)) = path.file_name().and_then(|n| n.to_str()).and_then(split_cargo_unit_hash)
        {
            fp_by_profile_hash.entry((profile.to_path_buf(), h.to_owned()))
                .and_modify(|cur| { if cur.as_deref() != Some(path.as_path()) { *cur = None; } })
                .or_insert(Some(path.clone()));
        }
    }
    let dep_unit_dir = |path: &Path| -> Option<PathBuf> {
        let parent = path.parent()?;
        let pname = parent.file_name()?.to_str()?;
        if pname == "out" {
            return parent.parent().map(|p| p.join("fingerprint")).filter(|p| p.is_dir() && p.starts_with(cache_dir));
        }
        let gp = parent.parent()?;
        if gp.file_name().is_some_and(|n| n == "build") && split_cargo_unit_hash(pname).is_some() {
            return gp.parent().map(|p| p.join(".fingerprint").join(pname)).filter(|p| p.is_dir() && p.starts_with(cache_dir));
        }
        if matches!(pname, "deps" | "examples")
            && let Some((_, h)) = path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash)
        {
            return fp_by_profile_hash.get(&(gp.to_path_buf(), h.to_owned())).and_then(Clone::clone);
        }
        None
    };
    let mut unit_deps: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut unit_pkg_rels: HashMap<PathBuf, (String, Vec<String>)> = HashMap::new();
    let mut hash_to_unit: HashMap<(String, String), Option<PathBuf>> = HashMap::new();
    let mut run_bs_units: Vec<(PathBuf, String, PathBuf)> = Vec::new();
    for (path, kind) in work {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        match kind {
            CargoFileKind::DepInfo => {
                if let Some(unit_dir) = dep_unit_dir(path)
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
                        let rels = entries.into_iter().filter_map(|(k, r)| {
                            (k == BinDepKind::Package).then(|| std::str::from_utf8(&raw[r]).ok().map(str::to_owned)).flatten()
                        }).collect();
                        unit_pkg_rels.insert(unit_dir.to_path_buf(), (pkg, rels));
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
    let mut manifest_names: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut unit_roots: HashMap<PathBuf, PkgRoot> = HashMap::new();
    let mut manifest_matches = |canon_d: &Path, pkg: &str| -> bool {
        manifest_names.entry(canon_d.to_path_buf()).or_insert_with(|| {
            read_regular_toml(&canon_d.join("Cargo.toml")).ok().flatten().and_then(|v| toml_pkg_name(&v).map(str::to_owned))
        }).as_deref() == Some(pkg)
    };

    for (unit_dir, (pkg, pkg_rels)) in &unit_pkg_rels {
        let Some(dep_toks) = unit_deps.get(unit_dir) else { continue };
        let clean_rels: Vec<String> = pkg_rels.iter()
            .filter(|r| !r.is_empty() && !Path::new(r).is_absolute() && !Path::new(r).components().any(|c| matches!(c, Component::ParentDir)))
            .map(|r| if cfg!(windows) { r.replace('\\', "/") } else { r.clone() })
            .collect();
        if clean_rels.is_empty() { continue; }
        let mut common: Option<HashMap<PathBuf, bool>> = None;
        for rel in &clean_rels {
            let mut matched: HashMap<PathBuf, bool> = HashMap::new();
            for tok in dep_toks {
                let norm: std::borrow::Cow<'_, str> = if cfg!(windows) && tok.contains('\\') { tok.replace('\\', "/").into() } else { tok.into() };
                let (cand, is_abs) = if let Some(ws_sub) = wctx.strip_ws_prefix(&norm) {
                    let Some(pfx) = (if ws_sub == rel { Some("") } else { ws_sub.strip_suffix(rel.as_str()).and_then(|p| p.strip_suffix('/')) }) else { continue };
                    (lex_join(wctx.root, pfx), true)
                } else if is_abs_dep_path(tok) {
                    let Some(pfx) = norm.strip_suffix(rel.as_str()).and_then(|p| p.strip_suffix('/')) else { continue };
                    (PathBuf::from(if pfx.is_empty() { "/" } else { pfx }), true)
                } else {
                    let Some(pfx) = (if norm == rel.as_str() { Some("") } else { norm.strip_suffix(rel.as_str()).and_then(|p| p.strip_suffix('/')) }) else { continue };
                    (lex_join(&ws_base, pfx), false)
                };
                if let Ok(canon_r) = fs::canonicalize(&cand)
                    && !wctx.in_managed_cache(&canon_r)
                    && manifest_matches(&canon_r, pkg)
                {
                    matched.entry(canon_r).and_modify(|a| *a |= is_abs).or_insert(is_abs);
                }
            }
            if matched.is_empty() { common = Some(HashMap::new()); break; }
            common = Some(match common {
                None => matched,
                Some(prev) => prev.into_iter().filter_map(|(k, a)| matched.get(&k).map(|&b| (k, a || b))).collect(),
            });
        }
        let Some(cands) = common else { continue };
        if cands.len() != 1 { continue; }
        let (canon_r, is_abs) = cands.into_iter().next().unwrap();
        if !is_abs {
            let inv = inv.get_or_insert_with(|| RepoInventory::scan(canon_root, &ws_base, wctx, cache_dir));
            if !inv.clean || inv.ambiguous.contains(pkg) || inv.pkgs.get(pkg).is_none_or(|rs| rs.len() != 1 || rs[0] != canon_r) {
                continue;
            }
        }
        unit_roots.insert(unit_dir.clone(), pkg_root_from_canon(canon_r, canon_root));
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
                let Some(Some(compile_dir)) = hash_to_unit.get(&(pkg.clone(), hex)) else { ok = false; break; };
                let Some(root) = unit_roots.get(compile_dir) else { ok = false; break; };
                if resolved.as_ref().is_some_and(|prev| prev != root) { ok = false; break; }
                resolved = Some(root.clone());
            }
        }
        if ok && let Some(root) = resolved { unit_roots.insert(run_dir, root); }
    }
    (unit_roots, has_ws_manifest)
}

pub(super) struct WalkState<'a> {
    pub dir_cache: &'a mut HashMap<PathBuf, Option<String>>,
    pub visited: HashSet<PathBuf>,
    pub budget: usize,
}

pub(super) fn trace_path_to_workspace(base: &Path, rel: &Path, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize) -> Option<String> {
    let mut queue = VecDeque::new();
    push_path_components(rel, &mut PathBuf::new(), &mut queue, false);
    trace_with_dirs(base, queue, wctx, state, depth)
}

fn trace_with_dirs(
    base: &Path, queue: VecDeque<std::ffi::OsString>, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize,
) -> Option<String> {
    if depth > 32 { return Some(wctx.unbumpable[0].clone()); }
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    trace_symlink_queue(base, queue, canon_root, wctx.unbumpable, false, &|p| wctx.is_managed_cache(p), &mut |dir| {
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
                if let Some(u) = trace_path_to_workspace(&d, Path::new(&entry.file_name()), wctx, state, depth + 1) {
                    hit = Some(u);
                    break 'walk;
                }
            } else if ft.is_dir() && entry.file_name() != ".git" && state.visited.insert(p.clone()) {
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
    let base = match root {
        PkgRoot::Workspace(b) => {
            if let Some(u) = dep_matches_unbumpable(q, wctx.root, wctx.new_prefix, wctx.old_prefix, Some(b), wctx.unbumpable, false) { return Some(u.to_owned()); }
            if b.is_empty() { canon_root.to_path_buf() } else { canon_root.join(b) }
        }
        PkgRoot::External(ext_dir) => ext_dir.clone(),
    };
    let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
    trace_path_to_workspace(&base, Path::new(q), wctx, &mut state, 0)
}

pub(super) fn trace_abs_hit(p: &str, wctx: &WatchCtx<'_>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let norm: std::borrow::Cow<'_, str> = if cfg!(windows) && p.contains('\\') { p.replace('\\', "/").into() } else { p.into() };
    let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
    if let Some(r) = wctx.strip_ws_prefix(&norm) { return trace_path_to_workspace(canon_root, Path::new(r), wctx, &mut state, 0); }
    let (mut base, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(Path::new(p), &mut base, &mut q, true);
    if base.as_os_str().is_empty() { return Some(wctx.unbumpable[0].clone()); }
    trace_with_dirs(&base, q, wctx, &mut state, 0)
}

pub(super) fn fingerprint_json_hits(val: &Value, wctx: &WatchCtx<'_>, unit_root: Option<&PkgRoot>, strict_unproved: bool, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| s.contains("s (")) {
            let Some(r) = unit_root else { return Some(wctx.unbumpable[0].clone()); };
            if let Some(u) = root_rel_hits(r, ".", wctx, dir_cache) { return Some(u); }
            continue;
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            if !Path::new(p).is_absolute() {
                if let Some(r) = unit_root {
                    if let Some(u) = root_rel_hits(r, p, wctx, dir_cache) { return Some(u); }
                    continue;
                }
                if strict_unproved || p.is_empty() || p == "." { return Some(wctx.unbumpable[0].clone()); }
                if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, None, wctx.unbumpable, true) { return Some(u.to_owned()); }
                continue;
            }
            if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, None, wctx.unbumpable, true) { return Some(u.to_owned()); }
            if let Some(u) = trace_abs_hit(p, wctx, dir_cache) { return Some(u); }
        }
    }
    None
}
