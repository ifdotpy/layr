//! Cargo package-root proving and bounded symlink-aware watch verification.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::cache_common::{
    dep_matches_unbumpable, is_abs_dep_path, is_unbumpable_or_ancestor, path_overlaps_unbumpable,
    symlink_chain_hits,
};

use super::{
    for_each_makefile_prereq, split_cargo_unit_hash, unit_pkg_and_hash_from_fingerprint,
    CargoFileKind,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PkgRoot { Workspace(String), External(PathBuf) }

#[derive(Clone, Debug, Default)]
pub(super) struct PkgScope {
    pub roots: Vec<PkgRoot>,
    pub complete: bool,
}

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

fn cargo_profile_name(cache_dir: &Path, path: &Path) -> Option<String> {
    let comps: Vec<&str> = path.strip_prefix(cache_dir).ok()?
        .components().filter_map(|c| c.as_os_str().to_str()).collect();
    if let Some(i) = comps.iter().position(|c| matches!(*c, ".fingerprint" | "build" | "deps" | "examples")) {
        return i.checked_sub(1).map(|p| comps[p].to_owned());
    }
    (comps.len() >= 2).then(|| comps[comps.len() - 2].to_owned())
}

/// Bounded scan of `canon_root` for any `Cargo.toml` outside `seeded_dirs` (other workspaces or
/// standalone packages in the same repo that could share a `--target-dir`). Stays strictly inside
/// `canon_root` (does not traverse symlinks to external trees), checks `is_file()` before reading
/// so special files like FIFOs never stall verification, records colliding package names, and
/// returns `false` if any manifest/dir cannot be read or the entry budget is reached.
fn scan_repo_other_cargo_manifests(
    canon_root: &Path, seeded_dirs: &HashSet<PathBuf>, wctx: &WatchCtx<'_>, cache_dir: &Path,
) -> (HashSet<String>, bool) {
    let (mut colliding, mut complete, mut budget) = (HashSet::new(), true, 0usize);
    let mut visited = HashSet::from([canon_root.to_path_buf()]);
    let mut stack = vec![canon_root.to_path_buf()];
    'walk: while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { complete = false; continue; };
        for entry in rd {
            budget += 1;
            if budget > 100_000 { complete = false; break 'walk; }
            let Ok(entry) = entry else { complete = false; continue; };
            let name = entry.file_name();
            if name == ".git" { continue; }
            let p = entry.path();
            if p == cache_dir || p == wctx.ws_cache || wctx.is_managed_cache(&p) { continue; }
            if name == "Cargo.toml" {
                if !seeded_dirs.contains(&dir) {
                    match fs::metadata(&p) {
                        Ok(m) if m.is_file() => match fs::read_to_string(&p).ok().and_then(|s| toml::from_str::<toml::Value>(&s).ok()) {
                            Some(v) => { if let Some(pkg) = toml_pkg_name(&v) { colliding.insert(pkg.to_owned()); } }
                            None => complete = false,
                        },
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                        _ => complete = false,
                    }
                }
                continue;
            }
            let Ok(ft) = entry.file_type() else { complete = false; continue; };
            if ft.is_dir() {
                if visited.insert(p.clone()) { stack.push(p); }
            } else if ft.is_symlink()
                && let Ok(canon_d) = fs::canonicalize(&p)
                && canon_d.starts_with(canon_root)
                && canon_d.is_dir()
                && canon_d != cache_dir
                && !wctx.is_managed_cache(&canon_d)
                && !wctx.canon_cache.is_some_and(|c| canon_d.starts_with(c))
                && visited.insert(canon_d.clone())
            {
                stack.push(canon_d);
            }
        }
    }
    (colliding, complete)
}

fn toml_pkg_name(val: &toml::Value) -> Option<&str> {
    val.get("package").or_else(|| val.get("project"))?.get("name")?.as_str()
}

fn resolve_dir_pkg(
    dir: &Path, canon_root: &Path, canon_cache: Option<&Path>,
    cache: &mut HashMap<PathBuf, Option<(String, PkgRoot)>>,
) -> Option<(String, PkgRoot)> {
    let mut visited = Vec::new();
    let (mut cur, mut result) = (Some(dir), None);
    for _ in 0..32 {
        let Some(d) = cur else { break };
        if let Some(hit) = cache.get(d) { result = hit.clone(); break; }
        visited.push(d.to_path_buf());
        if d.join("Cargo.toml").is_file() {
            result = fs::read_to_string(d.join("Cargo.toml")).ok()
                .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
                .and_then(|v| toml_pkg_name(&v).map(str::to_owned))
                .and_then(|name| {
                    let canon_d = fs::canonicalize(d).ok()?;
                    if canon_cache.is_some_and(|c| canon_d.starts_with(c)) { return None; }
                    let root = match canon_d.strip_prefix(canon_root) {
                        Ok(rel) => PkgRoot::Workspace(rel.to_string_lossy().replace('\\', "/")),
                        Err(_) => PkgRoot::External(canon_d),
                    };
                    Some((name, root))
                });
            break;
        }
        cur = d.parent();
    }
    for d in visited { cache.insert(d, result.clone()); }
    result
}

pub(super) fn star_match(pat: &str, name: &str) -> bool {
    let mut parts = pat.split('*');
    let Some(first) = parts.next() else { return true };
    let Some(mut rest) = name.strip_prefix(first) else { return false };
    let Some(last) = parts.next_back() else { return rest.is_empty() };
    let Some(mid) = rest.strip_suffix(last) else { return false };
    rest = mid;
    for p in parts { let Some(i) = rest.find(p) else { return false }; rest = &rest[i + p.len()..]; }
    true
}

fn collect_toml_path_deps(val: &toml::Value, base: &Path, out: &mut Vec<PathBuf>) {
    let Some(tbl) = val.as_table() else { return };
    if let Some(p) = tbl.get("path").and_then(toml::Value::as_str) { out.push(base.join(p)); }
    for v in tbl.values() { if v.is_table() { collect_toml_path_deps(v, base, out); } }
}

fn seed_workspace_pkg_roots(
    ws_base: &Path, canon_root: &Path, wctx: &WatchCtx<'_>, map: &mut BTreeMap<String, PkgScope>,
) -> (bool, bool, HashSet<PathBuf>) {
    let (mut queue, mut seen, mut complete) = (vec![ws_base.to_path_buf()], HashSet::new(), true);
    while let Some(dir) = queue.pop() {
        if seen.len() >= 512 { complete = false; break; }
        let manifest = dir.join("Cargo.toml");
        match fs::metadata(&manifest) {
            Ok(m) if m.is_file() => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => continue,
            _ => { complete = false; continue; }
        }
        let Ok(canon_d) = fs::canonicalize(&dir) else { complete = false; continue; };
        if !seen.insert(canon_d.clone()) || wctx.is_managed_cache(&canon_d) || wctx.canon_cache.is_some_and(|c| canon_d.starts_with(c)) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(canon_d.join("Cargo.toml")) else { complete = false; continue; };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else { complete = false; continue; };
        if let Some(name) = toml_pkg_name(&val) {
            let root = match canon_d.strip_prefix(canon_root) {
                Ok(rel) => PkgRoot::Workspace(rel.to_string_lossy().replace('\\', "/")),
                Err(_) => PkgRoot::External(canon_d.clone()),
            };
            let scope = map.entry(name.to_owned()).or_insert_with(|| PkgScope { roots: Vec::new(), complete: true });
            if !scope.roots.contains(&root) { scope.roots.push(root); }
        }
        if let Some(members) = val.get("workspace").and_then(|w| w.get("members")).and_then(toml::Value::as_array) {
            for pat in members.iter().filter_map(toml::Value::as_str) {
                if is_abs_dep_path(pat) || pat.contains(['?', '[', ']', '\\']) || pat.contains("**") {
                    complete = false;
                    continue;
                }
                let mut frontier = vec![canon_d.clone()];
                for seg in pat.split('/').filter(|s| !s.is_empty() && *s != ".") {
                    let mut next = Vec::new();
                    for d in frontier {
                        if !seg.contains('*') { next.push(d.join(seg)); }
                        else if let Ok(rd) = fs::read_dir(&d) {
                            for entry in rd {
                                let Ok(e) = entry else { complete = false; continue; };
                                let p = e.path();
                                match fs::metadata(&p) {
                                    Ok(m) if m.is_dir() && star_match(seg, &e.file_name().to_string_lossy()) => next.push(p),
                                    Ok(_) => {}
                                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(_) => complete = false,
                                }
                            }
                        } else { complete = false; }
                        if next.len() >= 512 { complete = false; break; }
                    }
                    frontier = next;
                }
                queue.extend(frontier);
            }
        }
        collect_toml_path_deps(&val, &canon_d, &mut queue);
    }
    // Check `Cargo.lock` directly: any package name with >= 2 versions where at least one is a
    // local/path package (no `source` field) is marked incomplete so multi-version local collisions
    // always fail closed regardless of workspace manifest layout.
    let has_manifest = !seen.is_empty();
    if has_manifest {
        let lock_path = ws_base.join("Cargo.lock");
        match fs::metadata(&lock_path) {
            Ok(m) if m.is_file() => match fs::read_to_string(&lock_path).ok().and_then(|s| toml::from_str::<toml::Value>(&s).ok()) {
                Some(v) => {
                    let mut counts: HashMap<String, (usize, bool)> = HashMap::new();
                    for pkg in v.get("package").and_then(toml::Value::as_array).into_iter().flatten() {
                        if let Some(name) = pkg.get("name").and_then(toml::Value::as_str) {
                            let e = counts.entry(name.to_owned()).or_insert((0, false));
                            e.0 += 1;
                            if pkg.get("source").is_none() { e.1 = true; }
                        }
                    }
                    for (name, (n, has_local)) in counts {
                        if n >= 2 && has_local { map.entry(name).or_default().complete = false; }
                    }
                }
                None => complete = false,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => complete = false,
        }
    }
    (has_manifest, complete, seen)
}

pub(super) fn collect_cargo_pkg_roots(wctx: &WatchCtx<'_>, cache_dir: &Path, work: &[(PathBuf, CargoFileKind)]) -> (BTreeMap<String, PkgScope>, bool) {
    let Some(canon_root) = wctx.canon_root else { return (BTreeMap::new(), false) };
    let ws_base = wctx.ws_rel.map_or_else(|| wctx.root.to_path_buf(), |w| wctx.root.join(w));
    let canon_norm = canon_root.to_string_lossy().replace('\\', "/");
    let canon_norm = canon_norm.trim_end_matches('/');
    // Map unit hashes to exact Cargo package names, record exact build-script hashes, and detect
    // cross-workspace ambiguity per `(profile_name, pkg)` via:
    // 1. Multiple distinct `build-script-*.json` hashes sharing identical build configuration
    //    `(profile_name, pkg, features, declared_features, target, profile_hash, rustflags, config)`
    //    (separates external sibling workspaces of different versions while keeping `build+check`,
    //    `clippy`, `--features`, `--target <triple>`, `links`-deps, and `--all-targets` warm).
    // 2. Inconsistent build-script dependency presence (e.g. outer `build = false` + inner `build.rs`).
    // 3. Test-only surviving units with no live `bin-*`/`lib-*`/`example-*` producer in that profile
    //    (prevents an orphaned outer aggregate `.d` from certifying a subsequent inner test run).
    let mut hash_to_pkg: HashMap<String, Option<String>> = HashMap::new();
    let mut build_script_hashes: HashSet<String> = HashSet::new();
    let mut seen_bs_cfg: HashMap<(String, String, String), String> = HashMap::new();
    let mut has_run_bs: HashSet<(String, String)> = HashSet::new();
    let mut non_script_without_bs: HashSet<(String, String)> = HashSet::new();
    let mut has_test_unit: HashSet<(String, String)> = HashSet::new();
    let mut has_non_test_unit: HashSet<(String, String)> = HashSet::new();
    let mut ambiguous_profile_pkgs: HashSet<(String, String)> = HashSet::new();
    for (path, kind) in work {
        if !matches!(kind, CargoFileKind::FingerprintJson | CargoFileKind::Timestamp) { continue; }
        if let Some((pkg, hash)) = unit_pkg_and_hash_from_fingerprint(path) {
            if *kind == CargoFileKind::FingerprintJson
                && let Some(fname) = path.file_name().and_then(|n| n.to_str())
                && let Some(prof) = cargo_profile_name(cache_dir, path)
            {
                let is_bs = fname.starts_with("build-script-");
                let is_run = fname.starts_with("run-build-script-");
                let pp = (prof, pkg.clone());
                if is_bs {
                    build_script_hashes.insert(hash.clone());
                    if let Ok(raw) = fs::read_to_string(path)
                        && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    {
                        let cfg_key = format!(
                            "{}|{}|{}|{}|{}|{}",
                            val.get("features").unwrap_or(&Value::Null),
                            val.get("declared_features").unwrap_or(&Value::Null),
                            val.get("target").unwrap_or(&Value::Null),
                            val.get("profile").unwrap_or(&Value::Null),
                            val.get("rustflags").unwrap_or(&Value::Null),
                            val.get("config").unwrap_or(&Value::Null),
                        );
                        let prev = seen_bs_cfg.entry((pp.0.clone(), pp.1.clone(), cfg_key)).or_insert_with(|| hash.clone());
                        if *prev != hash { ambiguous_profile_pkgs.insert(pp.clone()); }
                    }
                } else if is_run {
                    has_run_bs.insert(pp);
                } else {
                    if fname.starts_with("test-") { has_test_unit.insert(pp.clone()); }
                    else { has_non_test_unit.insert(pp.clone()); }
                    if let Ok(raw) = fs::read_to_string(path)
                        && let Ok(val) = serde_json::from_str::<Value>(&raw)
                        && let Some(deps) = val.get("deps").and_then(Value::as_array)
                        && !deps.iter().any(|d| d.get(1).and_then(Value::as_str).is_some_and(|n| n.starts_with("build_script_")))
                    {
                        non_script_without_bs.insert(pp);
                    }
                }
            }
            hash_to_pkg.entry(hash)
                .and_modify(|cur| { if cur.as_deref() != Some(pkg.as_str()) { *cur = None; } })
                .or_insert(Some(pkg));
        }
    }
    for pp in &has_run_bs {
        if non_script_without_bs.contains(pp) || (has_test_unit.contains(pp) && !has_non_test_unit.contains(pp)) {
            ambiguous_profile_pkgs.insert(pp.clone());
        }
    }
    let (mut map, mut dir_pkgs) = (BTreeMap::<String, PkgScope>::new(), HashMap::<PathBuf, Option<(String, PkgRoot)>>::new());
    let (ws_has_manifest, mut ws_complete, seeded_dirs) = seed_workspace_pkg_roots(&ws_base, canon_root, wctx, &mut map);
    let (colliding_pkgs, repo_scan_complete) = if ws_has_manifest {
        scan_repo_other_cargo_manifests(canon_root, &seeded_dirs, wctx, cache_dir)
    } else {
        (HashSet::new(), true)
    };
    let mut abs_pkg_roots: HashMap<(String, String), Vec<PkgRoot>> = HashMap::new();
    let mut abs_paths: HashSet<(String, PathBuf)> = HashSet::new();
    let mut unit_abs_proved: HashSet<(String, String)> = HashSet::new();
    let mut unit_deps: Vec<(String, String, Option<String>, bool, String)> = Vec::new();
    let is_cache = |p: &Path| p.starts_with(cache_dir) || p.starts_with(&wctx.ws_cache) || wctx.canon_cache.is_some_and(|c| p.starts_with(c));
    let abs_cand = |tok: &str, norm: &str| -> Option<PathBuf> {
        if let Some(r) = wctx.strip_ws_prefix(norm)
            .or_else(|| norm.strip_prefix(canon_norm).and_then(|r| r.strip_prefix('/')).map(|r| r.trim_start_matches('/')))
        {
            Some(lex_join(wctx.root, r))
        } else if Path::new(tok).is_absolute() { Some(PathBuf::from(tok)) } else { None }
    };
    let is_env_tok = |tok: &str| {
        let b = tok.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !matches!(b.get(2), Some(b'/' | b'\\'))
    };
    // Pass 1: gather positive per-profile-name absolute-path evidence from ALL `.d` files
    // (including `<profile>/<name>.d` and `<triple>/<profile>/<name>.d`).
    // Any absolute workspace path outside `seeded_dirs` proves this target dir was built by another workspace.
    for (path, kind) in work {
        if *kind != CargoFileKind::DepInfo { continue; }
        let (Some(prof), Ok(text)) = (cargo_profile_name(cache_dir, path), fs::read_to_string(path)) else { continue };
        let unit_info = unit_pkg_and_hash_from_fingerprint(path);
        let in_build_dir = unit_info.is_some() && path.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == "build");
        let (pkg, dep_hash) = match unit_info {
            Some((p, h)) => (Some(p), Some(h)),
            None => match path.file_stem().and_then(|s| s.to_str()).and_then(split_cargo_unit_hash) {
                Some((_, h)) => (hash_to_pkg.get(h).and_then(Clone::clone), Some(h.to_owned())),
                None => (None, None),
            },
        };
        for_each_makefile_prereq(&text, |tok| {
            if is_env_tok(tok) { return false; }
            let norm: std::borrow::Cow<'_, str> = if cfg!(windows) && tok.contains('\\') { tok.replace('\\', "/").into() } else { tok.into() };
            let Some(cand) = abs_cand(tok, &norm) else { return false };
            if is_cache(&cand) { return false; }
            let dir = if cand.is_dir() { Some(cand.as_path()) } else { cand.parent() };
            if let Some(d) = dir
                && let Some((found_pkg, found_root)) = resolve_dir_pkg(d, canon_root, wctx.canon_cache, &mut dir_pkgs)
            {
                if let PkgRoot::Workspace(ref rel) = found_root {
                    let canon_d = if rel.is_empty() { canon_root.to_path_buf() } else { canon_root.join(rel) };
                    if !seeded_dirs.contains(&canon_d) { ws_complete = false; }
                }
                let ar = abs_pkg_roots.entry((prof.clone(), found_pkg.clone())).or_default();
                if !ar.contains(&found_root) { ar.push(found_root.clone()); }
                let scope = map.entry(found_pkg).or_insert_with(|| PkgScope { roots: Vec::new(), complete: ws_complete });
                if !scope.roots.contains(&found_root) { scope.roots.push(found_root); }
            }
            abs_paths.insert((prof.clone(), cand));
            false
        });
        if let Some(pkg) = pkg { unit_deps.push((prof, pkg, dep_hash, in_build_dir, text)); }
    }
    // Pass 2: verify each unit `.d` file against same-profile-name absolute evidence, repo-wide
    // manifest uniqueness, and build-script config consistency. Non-build-script relative paths
    // (such as `tests/*.rs` or `benches/*.rs`) are accepted when they resolve inside an already
    // proven root for `(prof, pkg)` and the package name is unique across the repository.
    for (prof, pkg, dep_hash, in_build_dir, text) in unit_deps {
        let is_build_script_dep = in_build_dir || dep_hash.as_deref().is_some_and(|h| build_script_hashes.contains(h));
        let pp = (prof.clone(), pkg.clone());
        let rel_blocked = !ws_has_manifest || !repo_scan_complete || colliding_pkgs.contains(&pkg) || ambiguous_profile_pkgs.contains(&pp);
        let (mut found_for_dep, mut found_abs, mut saw_rel, mut rel_proved) = (false, false, false, false);
        for_each_makefile_prereq(&text, |tok| {
            if is_env_tok(tok) { return false; }
            let norm: std::borrow::Cow<'_, str> = if cfg!(windows) && tok.contains('\\') { tok.replace('\\', "/").into() } else { tok.into() };
            let (cand, is_abs) = match abs_cand(tok, &norm) {
                Some(c) => (c, true),
                None => (lex_join(&ws_base, &norm), false),
            };
            if is_cache(&cand) { return false; }
            if !is_abs {
                saw_rel = true;
                if rel_blocked || !cand.exists() { return false; }
                if is_build_script_dep && !abs_paths.contains(&(prof.clone(), cand.clone())) { return false; }
                if abs_paths.contains(&(prof.clone(), cand.clone())) { rel_proved = true; }
            }
            let dir = if cand.is_dir() { Some(cand.as_path()) } else { cand.parent() };
            if let Some(d) = dir
                && let Some((found_pkg, found_root)) = resolve_dir_pkg(d, canon_root, wctx.canon_cache, &mut dir_pkgs)
                && found_pkg == pkg
                && (is_abs || abs_pkg_roots.get(&pp).is_some_and(|rs| rs.contains(&found_root)))
            {
                found_for_dep = true;
                if is_abs { found_abs = true; }
            }
            false
        });
        if found_abs && !saw_rel { unit_abs_proved.insert(pp); }
        if (!found_for_dep && !is_build_script_dep) || (is_build_script_dep && saw_rel && !rel_proved) {
            map.entry(pkg).or_default().complete = false;
        }
    }
    let abs_only_pkgs: HashSet<&str> = unit_abs_proved.iter().map(|(_, p)| p.as_str()).collect();
    for pp in &ambiguous_profile_pkgs {
        if !unit_abs_proved.contains(pp) {
            map.entry(pp.1.clone()).or_default().complete = false;
        }
    }
    let proved_pkgs: HashSet<&str> = abs_pkg_roots.keys().map(|(_, p)| p.as_str()).collect();
    for (pkg, scope) in &mut map {
        let needs_ws_unique = !abs_only_pkgs.contains(pkg.as_str());
        if !ws_complete
            || !proved_pkgs.contains(pkg.as_str())
            || (needs_ws_unique && (!repo_scan_complete || colliding_pkgs.contains(pkg)))
        {
            scope.complete = false;
        }
    }
    (map, ws_complete)
}

fn push_path_components(p: &Path, base: &mut PathBuf, queue: &mut VecDeque<OsString>) {
    for c in p.components() {
        match c {
            Component::Prefix(pr) => base.push(pr.as_os_str()),
            Component::RootDir => base.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
        }
    }
}

pub(super) struct WalkState<'a> {
    pub dir_cache: &'a mut HashMap<PathBuf, Option<String>>,
    pub visited: HashSet<PathBuf>,
    pub budget: usize,
}

/// Trace `base/rel` hop-by-hop (up to 16 symlink hops) preserving native OS path components and
/// checking whether any traversed component, resolved target, or symlink inside a resolved directory
/// overlaps `wctx.unbumpable` inside `canon_root` (fail-closed on unreadable/cyclic links, depth > 32,
/// or > 20k combined entries).
pub(super) fn trace_path_to_workspace(
    base: &Path, rel: &Path, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize,
) -> Option<String> {
    let mut queue = VecDeque::new();
    for c in rel.components() {
        match c {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
        }
    }
    trace_queue(base, queue, wctx, state, depth)
}

fn trace_queue(
    base: &Path, mut queue: VecDeque<OsString>, wctx: &WatchCtx<'_>, state: &mut WalkState<'_>, depth: usize,
) -> Option<String> {
    if depth > 32 { return Some(wctx.unbumpable[0].clone()); }
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let mut cur = base.to_path_buf();
    let mut hops = 0usize;
    let check_in_root = |p: &Path, at_end: bool| -> Option<String> {
        let rel = p.strip_prefix(canon_root).ok()?;
        let s: std::borrow::Cow<'_, str> = if cfg!(windows) { rel.to_string_lossy().replace('\\', "/").into() } else { rel.to_string_lossy() };
        if s.is_empty() { return at_end.then(|| wctx.unbumpable[0].clone()); }
        if at_end { path_overlaps_unbumpable(&s, wctx.unbumpable, false).map(str::to_owned) }
        else { is_unbumpable_or_ancestor(&s, wctx.unbumpable).map(str::to_owned) }
    };
    if let Some(hit) = check_in_root(&cur, queue.is_empty()) { return Some(hit); }
    while let Some(seg) = queue.pop_front() {
        if seg == ".." { cur.pop(); } else { cur.push(&seg); }
        if let Some(hit) = check_in_root(&cur, queue.is_empty()) { return Some(hit); }
        if wctx.is_managed_cache(&cur) && queue.is_empty() { return None; }
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                if hops > 16 { return Some(wctx.unbumpable[0].clone()); }
                let Ok(target) = fs::read_link(&cur) else { return Some(wctx.unbumpable[0].clone()); };
                let mut next_base = if target.is_absolute() { PathBuf::new() } else { cur.parent().unwrap_or(Path::new("/")).to_path_buf() };
                let mut next_q = VecDeque::new();
                push_path_components(&target, &mut next_base, &mut next_q);
                next_q.append(&mut queue);
                cur = next_base;
                queue = next_q;
                if let Some(hit) = check_in_root(&cur, queue.is_empty()) { return Some(hit); }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                while let Some(rest) = queue.pop_front() {
                    if rest == ".." { cur.pop(); } else { cur.push(rest); }
                    if let Some(hit) = check_in_root(&cur, queue.is_empty()) { return Some(hit); }
                }
                return None;
            }
            Err(_) => return Some(wctx.unbumpable[0].clone()),
        }
    }
    if wctx.is_managed_cache(&cur) { return None; }
    if fs::symlink_metadata(&cur).is_ok_and(|m| m.is_dir()) { return dir_symlinks_hit(&cur, wctx, state, depth); }
    None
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

pub(super) fn roots_rel_hits(roots: &[PkgRoot], rel: &str, wctx: &WatchCtx<'_>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let q = if rel.is_empty() { "." } else { rel };
    for r in roots {
        let base = match r {
            PkgRoot::Workspace(b) => {
                if let Some(u) = dep_matches_unbumpable(q, wctx.root, wctx.new_prefix, wctx.old_prefix, Some(b), wctx.unbumpable, false) { return Some(u.to_owned()); }
                if b.is_empty() { canon_root.to_path_buf() } else { canon_root.join(b) }
            }
            PkgRoot::External(ext_dir) => ext_dir.clone(),
        };
        let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
        if let Some(u) = trace_path_to_workspace(&base, Path::new(q), wctx, &mut state, 0) { return Some(u); }
    }
    None
}

pub(super) fn trace_abs_hit(p: &str, wctx: &WatchCtx<'_>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    let Some(canon_root) = wctx.canon_root else { return Some(wctx.unbumpable[0].clone()) };
    let norm: std::borrow::Cow<'_, str> = if cfg!(windows) && p.contains('\\') { p.replace('\\', "/").into() } else { p.into() };
    let mut state = WalkState { dir_cache, visited: HashSet::new(), budget: 0 };
    if let Some(r) = wctx.strip_ws_prefix(&norm) { return trace_path_to_workspace(canon_root, Path::new(r), wctx, &mut state, 0); }
    let (mut base, mut q) = (PathBuf::new(), VecDeque::new());
    push_path_components(Path::new(p), &mut base, &mut q);
    if base.as_os_str().is_empty() { return Some(wctx.unbumpable[0].clone()); }
    trace_queue(&base, q, wctx, &mut state, 0)
}

pub(super) fn fingerprint_json_hits(val: &Value, wctx: &WatchCtx<'_>, pkg_scope: Option<&PkgScope>, dir_cache: &mut HashMap<PathBuf, Option<String>>) -> Option<String> {
    for item in val.get("local")?.as_array()? {
        if item.get("Precalculated").and_then(Value::as_str).is_some_and(|s| s.contains("s (")) {
            match pkg_scope {
                Some(s) if s.complete && !s.roots.is_empty() => {
                    if let Some(u) = roots_rel_hits(&s.roots, ".", wctx, dir_cache) { return Some(u); }
                    continue;
                }
                _ => return Some(wctx.unbumpable[0].clone()),
            }
        }
        let Some(paths) = item.get("RerunIfChanged").and_then(|r| r.get("paths")).and_then(Value::as_array) else { continue };
        for p in paths.iter().filter_map(Value::as_str) {
            let rel_p = !Path::new(p).is_absolute();
            if rel_p {
                if let Some(s) = pkg_scope {
                    if let Some(u) = roots_rel_hits(&s.roots, p, wctx, dir_cache) { return Some(u); }
                    if !s.complete || s.roots.is_empty() { return Some(wctx.unbumpable[0].clone()); }
                    continue;
                }
                if p.is_empty() || p == "." { return Some(wctx.unbumpable[0].clone()); }
            }
            if let Some(u) = dep_matches_unbumpable(p, wctx.root, wctx.new_prefix, wctx.old_prefix, None, wctx.unbumpable, true) { return Some(u.to_owned()); }
            if !rel_p && let Some(u) = trace_abs_hit(p, wctx, dir_cache) { return Some(u); }
            if rel_p {
                for u in wctx.unbumpable {
                    let mut anc = u.as_str();
                    while let Some((dir, _)) = anc.rsplit_once('/') {
                        if let Some(hit) = symlink_chain_hits(wctx.root, &format!("{dir}/{p}"), wctx.unbumpable) { return Some(hit.to_owned()); }
                        anc = dir;
                    }
                }
            }
        }
    }
    None
}
