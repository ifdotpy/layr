//! Cargo package-root proving and bounded symlink-aware watch verification.
//!
//! Threat-model boundary: narrowing `Precalculated` and relative `RerunIfChanged` watches assumes
//! workspaces sharing a managed Cargo `target/` live inside the repository (outside `.git` and
//! `node_modules`), are referenced via declared `Cargo.toml` path dependencies, workspace
//! members, or `package.workspace` / workspace inheritance, or are linked by an in-repo directory
//! symlink (probing nested manifests under in-repo aliases and top-level manifests on external
//! directory symlinks, plus bounded literal members, workspace owners, and path dependencies,
//! without external directory enumeration; >512 external/aliased manifests fail closed). Acyclic
//! alias chains are always followed. Cyclic alias expansions and literal repeated symlink paths
//! `A / S / X` (where `canon(A) == canon(A / S)` and `X` contains a symlink) are cut to an
//! already-inspected `A / X` only when an unblocked symlink guard in `X` (checked rightmost-first;
//! any unblocked suffix symlink is sound, keyed by physical `(canon(parent), name)`) has not been
//! popped by `..` or crossed by an owner lookup that can observe `S` (allowing plain owner
//! crossings only when the guard is `X`'s first component, `S` starts with a symlink so no prefix
//! inside `S` is canonical, `canon(A)` and every intermediate `canon(A / S[..=k])` has no
//! `Cargo.toml`, and no symlink in `S` holds a strict guard), and any later conflicting crossing fails closed (in-repo cuts also fail closed
//! if a shrinking alias exists). If a manifest pops a cycle's own guard symlink (e.g.
//! `../../sibling` through a root `self -> .`), the cycle cannot be cut and fails closed at the cap.
//! Sharing a managed `target/` with an unlinked external workspace outside the repository (or
//! nested under `node_modules`) is unsupported because Cargo's `target/` metadata is
//! indistinguishable from ordinary single-workspace multi-command builds.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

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

    fn in_managed_cache(&self, p: &Path) -> bool {
        self.is_managed_cache(p) || self.canon_cache.is_some_and(|c| p.starts_with(c))
    }
}

fn norm_os_path(p: &Path) -> String {
    if cfg!(windows) { p.to_string_lossy().replace('\\', "/") } else { p.to_string_lossy().into_owned() }
}

type SymKey = (Rc<Path>, OsString);

#[derive(Default)]
struct PopTracker {
    lex: HashSet<SymKey>,
    owner_excl: HashSet<SymKey>,
    owner_plain: HashSet<SymKey>,
    guards: HashMap<SymKey, bool>,
}

impl PopTracker {
    fn is_blocked(&self, sym: &SymKey, allow_plain_owner: bool) -> bool {
        self.lex.contains(sym)
            || self.owner_excl.contains(sym)
            || (!allow_plain_owner && self.owner_plain.contains(sym))
    }

    fn record_lex(&mut self, sym: SymKey, complete: &mut bool) {
        if self.guards.contains_key(&sym) { *complete = false; }
        self.lex.insert(sym);
    }

    fn record_owner(&mut self, sym: SymKey, has_excl: bool, complete: &mut bool) {
        if let Some(&allow_plain) = self.guards.get(&sym) && (has_excl || !allow_plain) {
            *complete = false;
        }
        if has_excl { self.owner_excl.insert(sym); } else { self.owner_plain.insert(sym); }
    }

    fn add_guard(&mut self, sym: SymKey, allow_plain_owner: bool) {
        self.guards.entry(sym).and_modify(|a| *a &= allow_plain_owner).or_insert(allow_plain_owner);
    }
}

struct CanonCache {
    map: HashMap<PathBuf, (Rc<Path>, bool)>,
    bytes: usize,
}

fn canon_entry_cached(p: &Path, canon_cache: &mut CanonCache) -> Result<Option<(Rc<Path>, bool)>, ()> {
    if let Some((hit, sym)) = canon_cache.map.get(p) { return Ok(Some((Rc::clone(hit), *sym))); }
    let sym = match fs::symlink_metadata(p) {
        Ok(m) => m.is_symlink(),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(()),
    };
    let canon: Rc<Path> = match fs::canonicalize(p) {
        Ok(c) => Rc::from(c.into_boxed_path()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
        Err(_) => return Err(()),
    };
    let entry_bytes = p.as_os_str().len() + canon.as_os_str().len() + 64;
    if canon_cache.bytes + entry_bytes <= 4 * 1024 * 1024 {
        canon_cache.bytes += entry_bytes;
        canon_cache.map.insert(p.to_path_buf(), (Rc::clone(&canon), sym));
    }
    Ok(Some((canon, sym)))
}

fn canon_sym_key(p: &Path, canon_cache: &mut CanonCache) -> Result<Option<SymKey>, ()> {
    if p.as_os_str().is_empty() { return Ok(None); }
    let is_sym = if let Some((_, sym)) = canon_cache.map.get(p) {
        *sym
    } else {
        match fs::symlink_metadata(p) {
            Ok(m) => m.is_symlink(),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(None),
            Err(_) => return Err(()),
        }
    };
    if !is_sym { return Ok(None); }
    let Some(name) = p.file_name() else { return Err(()) };
    let parent = match p.parent() {
        Some(par) if !par.as_os_str().is_empty() => par,
        _ => Path::new("."),
    };
    match canon_entry_cached(parent, canon_cache)? {
        Some((cp, _)) => Ok(Some((cp, name.to_os_string()))),
        None => Err(()),
    }
}

fn check_lex_sym_pop(p: &Path, canon_cache: &mut CanonCache, popped: &mut PopTracker, complete: &mut bool) {
    if !*complete || p.as_os_str().is_empty() { return; }
    match canon_sym_key(p, canon_cache) {
        Ok(Some(sk)) => popped.record_lex(sk, complete),
        Ok(None) => {}
        Err(()) => *complete = false,
    }
}

fn lex_norm(mut out: PathBuf, p: &str, keep_root: bool, mut popped: Option<(&mut CanonCache, &mut PopTracker, &mut bool)>) -> PathBuf {
    for c in Path::new(p).components() {
        match c {
            Component::Prefix(pr) if keep_root => out.push(pr.as_os_str()),
            Component::RootDir if keep_root => out.push(c.as_os_str()),
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if let Some((ref mut cc, ref mut pt, ref mut ok)) = popped { check_lex_sym_pop(&out, cc, pt, ok); }
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn lex_join(base: &Path, rel: &str) -> PathBuf { lex_norm(base.to_path_buf(), rel, false, None) }

fn lex_resolve(base: &Path, p: &str) -> PathBuf {
    lex_norm(if Path::new(p).is_absolute() { PathBuf::new() } else { base.to_path_buf() }, p, true, None)
}

fn lex_resolve_checked(base: &Path, p: &str, canon_cache: &mut CanonCache, popped: &mut PopTracker, complete: &mut bool) -> PathBuf {
    lex_norm(if Path::new(p).is_absolute() { PathBuf::new() } else { base.to_path_buf() }, p, true, Some((canon_cache, popped, complete)))
}

fn push_bounded<T>(
    cand: PathBuf, item: T, seen: &HashSet<PathBuf>,
    enqueued: &mut HashSet<PathBuf>, queue: &mut VecDeque<T>, complete: &mut bool,
) -> bool {
    if !*complete { return false; }
    if seen.contains(&cand) || !enqueued.insert(cand) { return true; }
    if queue.len() >= 4096 || enqueued.len() >= 8192 { *complete = false; return false; }
    queue.push_back(item);
    true
}

fn is_lex_alias_path(p: &Path, canon_d: &Path, canon_root: &Path, lex_root: &Path) -> bool {
    if p == canon_d { return false; }
    !p.strip_prefix(lex_root).ok().zip(canon_d.strip_prefix(canon_root).ok()).is_some_and(|(a, b)| a == b)
}

fn has_seen_cycle_reduction(
    p: &Path, canon_root: &Path, lex_root: &Path,
    seen: &HashSet<PathBuf>, canon_cache: &mut CanonCache, popped: &mut PopTracker,
) -> Result<bool, ()> {
    let mut start_skip = 0usize;
    if p.starts_with(canon_root) { start_skip = start_skip.max(canon_root.components().count().saturating_sub(1)); }
    if p.starts_with(lex_root) { start_skip = start_skip.max(lex_root.components().count().saturating_sub(1)); }
    let comps: Vec<_> = p.components().collect();
    let (mut cur, mut pos_by_canon, mut sym_indices) = (PathBuf::new(), HashMap::<Rc<Path>, Vec<usize>>::new(), Vec::<usize>::new());
    let (mut canon_by_idx, mut is_sym_by_idx) = (vec![None::<Rc<Path>>; comps.len()], vec![false; comps.len()]);
    for (i, c) in comps.iter().enumerate() {
        cur.push(c.as_os_str());
        if i < start_skip { continue; }
        let Some((canon, is_sym)) = canon_entry_cached(&cur, canon_cache)? else { return Ok(false) };
        if is_sym { sym_indices.push(i); is_sym_by_idx[i] = true; }
        canon_by_idx[i] = Some(Rc::clone(&canon));
        pos_by_canon.entry(canon).or_default().push(i);
    }
    let Some(&max_unblocked_sym) = sym_indices.iter().rev().find(|&&s| {
        s > start_skip + 1
            && canon_by_idx[s - 1].as_ref().is_some_and(|gp| !popped.is_blocked(&(Rc::clone(gp), comps[s].as_os_str().to_os_string()), true))
    }) else { return Ok(false) };
    for pos in pos_by_canon.values() {
        if pos.len() < 2 { continue; }
        for (pi, &i) in pos.iter().enumerate() {
            for &j in &pos[pi + 1..] {
                if j >= max_unblocked_sym { continue; }
                let mut reduced = PathBuf::new();
                for c in &comps[..=i] { reduced.push(c.as_os_str()); }
                for c in &comps[j + 1..] { reduced.push(c.as_os_str()); }
                if !seen.contains(&reduced) { continue; }
                for &guard_idx in sym_indices.iter().rev().filter(|&&s| s > j && s <= max_unblocked_sym) {
                    let Some(ref guard_parent) = canon_by_idx[guard_idx - 1] else { return Err(()) };
                    let guard_key: SymKey = (Rc::clone(guard_parent), comps[guard_idx].as_os_str().to_os_string());
                    let mut allow_plain_owner = guard_idx == j + 1 && is_sym_by_idx[i + 1];
                    let mut s_syms = Vec::new();
                    if allow_plain_owner {
                        for k in i..=j {
                            if k < j {
                                let Some(ref ck) = canon_by_idx[k] else { return Err(()) };
                                match fs::metadata(ck.join("Cargo.toml")) {
                                    Ok(_) => { allow_plain_owner = false; break; }
                                    Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                                    Err(_) => return Err(()),
                                }
                            }
                            if k > i && is_sym_by_idx[k] {
                                let Some(ref cp) = canon_by_idx[k - 1] else { return Err(()) };
                                let sk: SymKey = (Rc::clone(cp), comps[k].as_os_str().to_os_string());
                                if popped.guards.get(&sk) == Some(&false) { allow_plain_owner = false; break; }
                                s_syms.push(sk);
                            }
                        }
                    }
                    if popped.is_blocked(&guard_key, allow_plain_owner) { continue; }
                    if allow_plain_owner { for sk in s_syms { popped.owner_plain.insert(sk); } }
                    popped.add_guard(guard_key, allow_plain_owner);
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

struct DirWs {
    has_ws: bool,
    excludes: Vec<PathBuf>,
    all_exclude: bool,
    pkg_ws: Option<String>,
}
type WsCache = HashMap<Rc<Path>, Result<Rc<DirWs>, ()>>;

/// Bounded scan of `canon_root` for any `Cargo.toml` outside `seeded_dirs` (other workspaces or
/// standalone packages in the same repo that could share a `--target-dir`), plus bounded traversal
/// of their declared `path` dependencies, literal `workspace.members`, and external directory
/// symlink top-level manifests. Skips `.git` and `node_modules`, never enumerates directories
/// outside `canon_root`, checks `is_file()` before reading so special files like FIFOs never stall
/// verification, records colliding package names, and returns `false` if any manifest/dir cannot
/// be read, an external glob member cannot be bounded, or an entry cap is reached.
fn scan_repo_other_cargo_manifests(
    canon_root: &Path, seeded_dirs: &HashSet<PathBuf>, wctx: &WatchCtx<'_>, cache_dir: &Path,
) -> (HashSet<String>, bool) {
    let (mut colliding, mut complete, mut budget) = (HashSet::new(), true, 0usize);
    let (mut ext_queue, mut ext_seen, mut alias_seen_canon, mut ext_count) = (VecDeque::<PathBuf>::new(), HashSet::<PathBuf>::new(), HashSet::<PathBuf>::new(), 0usize);
    let mut enqueued: HashSet<PathBuf> = HashSet::new();
    let mut ws_anc_cache: WsCache = HashMap::new();
    let mut canon_cache = CanonCache { map: HashMap::new(), bytes: 0 };
    let mut popped = PopTracker::default();
    let lex_root = lex_resolve(wctx.root, ".");
    let mut aliases_by_target: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut has_shrinking_alias = false;
    let mut manifest_dirs: Vec<PathBuf> = seeded_dirs.iter().filter(|d| d.starts_with(canon_root)).cloned().collect();
    fn push_in_repo_aliases(
        dir: &Path, canon_root: &Path, aliases_by_target: &HashMap<PathBuf, Vec<PathBuf>>,
        ext_seen: &HashSet<PathBuf>, enqueued: &mut HashSet<PathBuf>, ext_queue: &mut VecDeque<PathBuf>,
        complete: &mut bool,
    ) {
        if aliases_by_target.is_empty() || !*complete { return; }
        for anc in dir.ancestors() {
            if !anc.starts_with(canon_root) { break; }
            if let Some(aliases) = aliases_by_target.get(anc) && let Ok(rel) = dir.strip_prefix(anc) {
                for alias_p in aliases {
                    let next = if rel.as_os_str().is_empty() { alias_p.clone() } else { alias_p.join(rel) };
                    if !push_bounded(next.clone(), next, ext_seen, enqueued, ext_queue, complete) { return; }
                }
            }
        }
    }
    fn inspect_manifest(
        mpath: &Path, base: &Path, canon_d: &Path, canon_root: &Path, lex_root: &Path,
        record_pkg: bool, colliding: &mut HashSet<String>, ext_seen: &HashSet<PathBuf>, enqueued: &mut HashSet<PathBuf>,
        ext_queue: &mut VecDeque<PathBuf>, ws_anc_cache: &mut WsCache, canon_cache: &mut CanonCache,
        popped: &mut PopTracker, complete: &mut bool,
    ) {
        if !*complete { return; }
        match fs::metadata(mpath) {
            Ok(m) if m.is_file() => match fs::read_to_string(mpath).ok().and_then(|s| toml::from_str::<toml::Value>(&s).ok()) {
                Some(v) => {
                    if record_pkg && let Some(pkg) = toml_pkg_name(&v) { colliding.insert(pkg.to_owned()); }
                    let mut push_refs = |b: &Path| {
                        if !*complete { return; }
                        if !collect_toml_path_deps(&v, b, canon_cache, popped, complete, &mut |d, ok| push_bounded(d.clone(), d, ext_seen, enqueued, ext_queue, ok)) {
                            return;
                        }
                        match find_workspace_owner(&v, b, ws_anc_cache, canon_cache, popped, complete) {
                            Ok(owners) => for ws_dir in owners {
                                if !push_bounded(ws_dir.clone(), ws_dir, ext_seen, enqueued, ext_queue, complete) { return; }
                            }
                            Err(()) => { *complete = false; return; }
                        }
                        if let Some(members) = v.get("workspace").and_then(|w| w.get("members")) {
                            let Some(arr) = members.as_array() else { *complete = false; return; };
                            for item in arr {
                                if !*complete { return; }
                                let Some(pat) = item.as_str() else { *complete = false; continue; };
                                if let Some((pfx, tail)) = pat.split_once(['*', '?', '[', ']', '\\']) {
                                    if is_abs_dep_path(pat) || pat.contains('\\') || tail.contains('/') || pat.contains("**") {
                                        *complete = false;
                                    } else {
                                        let anchor = lex_resolve_checked(b, pfx.rsplit_once('/').map_or("", |(d, _)| d), canon_cache, popped, complete);
                                        if !*complete { return; }
                                        match fs::canonicalize(&anchor) {
                                            Ok(c) if c.starts_with(canon_root) && (c == anchor || anchor.strip_prefix(lex_root).ok() == c.strip_prefix(canon_root).ok()) => {}
                                            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                                            _ => *complete = false,
                                        }
                                    }
                                } else {
                                    let m = lex_resolve_checked(b, pat, canon_cache, popped, complete);
                                    if !*complete || !push_bounded(m.clone(), m, ext_seen, enqueued, ext_queue, complete) { return; }
                                }
                            }
                        }
                    };
                    push_refs(base);
                    if canon_d != base { push_refs(canon_d); }
                    let mut lb1 = None;
                    if lex_root != canon_root {
                        if let Ok(rel) = base.strip_prefix(canon_root) {
                            let lb = if rel.as_os_str().is_empty() { lex_root.to_path_buf() } else { lex_root.join(rel) };
                            if lb != base && lb != canon_d { push_refs(&lb); lb1 = Some(lb); }
                        }
                        if let Ok(rel) = canon_d.strip_prefix(canon_root) {
                            let lb = if rel.as_os_str().is_empty() { lex_root.to_path_buf() } else { lex_root.join(rel) };
                            if lb != base && lb != canon_d && lb1.as_deref() != Some(lb.as_path()) { push_refs(&lb); }
                        }
                    }
                    if let Ok(cm) = fs::canonicalize(mpath) && let Some(mp) = cm.parent() && mp != base && mp != canon_d {
                        push_refs(mp);
                    }
                }
                None => *complete = false,
            },
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            _ => *complete = false,
        }
    }
    let mut visited = HashSet::from([canon_root.to_path_buf()]);
    let mut stack = vec![canon_root.to_path_buf()];
    'walk: while let Some(dir) = stack.pop() {
        if !complete { break 'walk; }
        let Ok(rd) = fs::read_dir(&dir) else { complete = false; break 'walk; };
        for entry in rd {
            if !complete { break 'walk; }
            budget += 1;
            if budget > 100_000 { complete = false; break 'walk; }
            let Ok(entry) = entry else { complete = false; break 'walk; };
            let name = entry.file_name();
            if name == ".git" || name == "node_modules" { continue; }
            let p = entry.path();
            if p == cache_dir || p == wctx.ws_cache || wctx.is_managed_cache(&p) { continue; }
            if name == "Cargo.toml" {
                if !seeded_dirs.contains(&dir) {
                    ext_seen.insert(dir.clone());
                    manifest_dirs.push(dir.clone());
                    inspect_manifest(&p, &dir, &dir, canon_root, &lex_root, true, &mut colliding, &ext_seen, &mut enqueued, &mut ext_queue, &mut ws_anc_cache, &mut canon_cache, &mut popped, &mut complete);
                    if !complete { break 'walk; }
                }
                continue;
            }
            let Ok(ft) = entry.file_type() else { complete = false; break 'walk; };
            if ft.is_dir() {
                if visited.insert(p.clone()) { stack.push(p); }
            } else if ft.is_symlink() && let Ok(canon_d) = fs::canonicalize(&p) && canon_d.is_dir() && !wctx.in_managed_cache(&canon_d) {
                if canon_d.starts_with(canon_root) {
                    if canon_d != cache_dir && visited.insert(canon_d.clone()) { stack.push(canon_d.clone()); }
                    if p != canon_d {
                        if p.components().count() < canon_d.components().count() { has_shrinking_alias = true; }
                        aliases_by_target.entry(canon_d).or_default().push(p);
                    }
                } else if !push_bounded(p.clone(), p, &ext_seen, &mut enqueued, &mut ext_queue, &mut complete) {
                    break 'walk;
                }
            }
        }
    }
    if complete {
        for m_dir in &manifest_dirs {
            push_in_repo_aliases(m_dir, canon_root, &aliases_by_target, &ext_seen, &mut enqueued, &mut ext_queue, &mut complete);
        }
    }
    while let Some(cand) = ext_queue.pop_front() {
        if !complete { break; }
        budget += 1;
        if budget > 100_000 { complete = false; break; }
        if ext_seen.contains(&cand) { continue; }
        match fs::metadata(&cand) {
            Ok(m) if m.is_dir() => {
                let Ok(canon_d) = fs::canonicalize(&cand) else { complete = false; continue; };
                if wctx.in_managed_cache(&canon_d) || (seeded_dirs.contains(&canon_d) && cand == canon_d) {
                    ext_seen.insert(cand);
                    continue;
                }
                let has_manifest = cand.join("Cargo.toml").exists();
                let is_lex_alias = is_lex_alias_path(&cand, &canon_d, canon_root, &lex_root);
                if is_lex_alias && alias_seen_canon.contains(&canon_d) {
                    match has_seen_cycle_reduction(&cand, canon_root, &lex_root, &ext_seen, &mut canon_cache, &mut popped) {
                        Ok(true) => {
                            if has_shrinking_alias { complete = false; break; }
                            continue;
                        }
                        Ok(false) => {}
                        Err(()) => { complete = false; break; }
                    }
                }
                ext_seen.insert(cand.clone());
                if is_lex_alias { alias_seen_canon.insert(canon_d.clone()); }
                if !canon_d.starts_with(canon_root) || (is_lex_alias && has_manifest) {
                    ext_count += 1;
                    if ext_count > 512 { complete = false; break; }
                }
                inspect_manifest(&cand.join("Cargo.toml"), &cand, &canon_d, canon_root, &lex_root, !seeded_dirs.contains(&canon_d), &mut colliding, &ext_seen, &mut enqueued, &mut ext_queue, &mut ws_anc_cache, &mut canon_cache, &mut popped, &mut complete);
                if has_manifest {
                    push_in_repo_aliases(&cand, canon_root, &aliases_by_target, &ext_seen, &mut enqueued, &mut ext_queue, &mut complete);
                }
            }
            Ok(_) => { ext_seen.insert(cand); }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => { ext_seen.insert(cand); }
            Err(_) => complete = false,
        }
    }
    (colliding, complete)
}

fn toml_pkg_name(val: &toml::Value) -> Option<&str> {
    val.get("package").or_else(|| val.get("project"))?.get("name")?.as_str()
}

fn toml_pkg_workspace(val: &toml::Value) -> Option<Result<&str, ()>> {
    let w = val.get("package").or_else(|| val.get("project"))?.get("workspace")?;
    Some(w.as_str().ok_or(()))
}

fn lookup_ws_dir(d: &Path, cache: &mut WsCache, canon_cache: &mut CanonCache) -> Result<(Option<Rc<DirWs>>, Option<SymKey>), ()> {
    let sym_key = canon_sym_key(d, canon_cache)?;
    let Some((canon_d, _)) = canon_entry_cached(d, canon_cache)? else { return Ok((None, sym_key)) };
    if !cache.contains_key(&canon_d) {
        let entry = (|| -> Result<Rc<DirWs>, ()> {
            let mut dw = DirWs { has_ws: false, excludes: Vec::new(), all_exclude: false, pkg_ws: None };
            let m = canon_d.join("Cargo.toml");
            match fs::metadata(&m) {
                Ok(md) if md.is_file() => {
                    let v = fs::read_to_string(&m).ok().and_then(|s| toml::from_str::<toml::Value>(&s).ok()).ok_or(())?;
                    if let Some(ws) = v.get("workspace") {
                        if !ws.is_table() { return Err(()); }
                        dw.has_ws = true;
                        match ws.get("exclude") {
                            None => {}
                            Some(ex) if ex.is_array() => for item in ex.as_array().unwrap() {
                                let s = item.as_str().ok_or(())?;
                                if is_abs_dep_path(s)
                                    || s.contains(['*', '?', '[', ']', '\\'])
                                    || Path::new(s).components().any(|c| matches!(c, Component::ParentDir))
                                {
                                    dw.all_exclude = true;
                                } else {
                                    dw.excludes.push(lex_norm(PathBuf::new(), s, false, None));
                                }
                            }
                            Some(_) => return Err(()),
                        }
                    }
                    if let Some(pw) = toml_pkg_workspace(&v) { dw.pkg_ws = Some(pw?.to_owned()); }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                _ => return Err(()),
            }
            Ok(Rc::new(dw))
        })();
        cache.insert(Rc::clone(&canon_d), entry);
    }
    Ok((Some(Rc::clone(cache.get(&canon_d).unwrap().as_ref().map_err(|&()| ())?)), sym_key))
}

fn find_workspace_owner(
    v: &toml::Value, b: &Path, ws_anc_cache: &mut WsCache, canon_cache: &mut CanonCache,
    popped: &mut PopTracker, complete: &mut bool,
) -> Result<Vec<PathBuf>, ()> {
    if let Some(ws) = v.get("workspace") && !ws.is_table() { return Err(()); }
    if let Some(ws) = toml_pkg_workspace(v) {
        let target = lex_resolve_checked(b, ws?, canon_cache, popped, complete);
        return if *complete { Ok(vec![target]) } else { Err(()) };
    }
    if v.get("workspace").is_some() { return Ok(Vec::new()); }
    let Some(parent) = b.parent() else { return Ok(Vec::new()) };
    let mut crossed: Vec<(SymKey, &Path, bool)> = Vec::new();
    if let Some(sk) = canon_sym_key(b, canon_cache)? { let ex = popped.owner_excl.contains(&sk); crossed.push((sk, b, ex)); }
    let (mut out, mut cur, mut reached_end) = (Vec::new(), Some(parent), false);
    for _ in 0..64 {
        let Some(d) = cur else { reached_end = true; break; };
        let (dw_opt, sym_key) = lookup_ws_dir(d, ws_anc_cache, canon_cache)?;
        let mut stop = false;
        if let Some(dw) = dw_opt {
            if dw.has_ws {
                out.push(d.to_path_buf());
                if dw.all_exclude || !dw.excludes.is_empty() {
                    if !dw.all_exclude && let Ok(rel) = b.strip_prefix(d) {
                        let rel_m = rel.join("Cargo.toml");
                        if !dw.excludes.iter().any(|ex| rel_m.starts_with(ex)) { stop = true; }
                    }
                    for (_, sp, is_excl) in &mut crossed {
                        if !*is_excl && (!stop || sp.parent().and_then(|p| p.strip_prefix(d).ok()).is_none_or(|pre| dw.excludes.iter().any(|ex| ex.starts_with(pre)))) {
                            *is_excl = true;
                        }
                    }
                } else { stop = true; }
            }
            if let Some(ref pw) = dw.pkg_ws {
                for (_, _, is_excl) in &mut crossed { *is_excl = true; }
                let target = lex_resolve_checked(d, pw, canon_cache, popped, complete);
                if !*complete { return Err(()); }
                out.push(target);
            }
        }
        if stop { reached_end = true; break; }
        let Some(next) = d.parent() else { reached_end = true; break; };
        if let Some(sk) = sym_key { let ex = popped.owner_excl.contains(&sk); crossed.push((sk, d, ex)); }
        cur = Some(next);
    }
    if !reached_end { return Err(()); }
    for (sym, _, is_excl) in crossed { popped.record_owner(sym, is_excl, complete); }
    Ok(out)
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
                        Ok(rel) => PkgRoot::Workspace(norm_os_path(rel)),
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

fn collect_toml_path_deps(
    val: &toml::Value, base: &Path, canon_cache: &mut CanonCache, popped: &mut PopTracker, complete: &mut bool, push: &mut impl FnMut(PathBuf, &mut bool) -> bool,
) -> bool {
    let Some(tbl) = val.as_table() else { return true };
    if let Some(p) = tbl.get("path").and_then(toml::Value::as_str) {
        let target = lex_resolve_checked(base, p, canon_cache, popped, complete);
        if !*complete || !push(target, complete) { return false; }
    }
    for v in tbl.values() {
        if v.is_table() && !collect_toml_path_deps(v, base, canon_cache, popped, complete, push) { return false; }
    }
    true
}

fn seed_workspace_pkg_roots(
    ws_base: &Path, canon_root: &Path, wctx: &WatchCtx<'_>, map: &mut BTreeMap<String, PkgScope>,
) -> (bool, bool, HashSet<PathBuf>) {
    let lex_root = lex_resolve(wctx.root, ".");
    let start = lex_resolve(ws_base, ".");
    let (mut queue, mut enqueued) = (VecDeque::from([start.clone()]), HashSet::from([start]));
    let (mut seen_lex, mut seen, mut alias_seen_canon) = (HashSet::new(), HashSet::new(), HashSet::new());
    let mut complete = true;
    let mut ws_anc_cache: WsCache = HashMap::new();
    let mut canon_cache = CanonCache { map: HashMap::new(), bytes: 0 };
    let mut popped = PopTracker::default();
    while let Some(dir) = queue.pop_front() {
        if !complete { break; }
        if seen.len() >= 512 || seen_lex.len() >= 4096 { complete = false; break; }
        let manifest = dir.join("Cargo.toml");
        match fs::metadata(&manifest) {
            Ok(m) if m.is_file() => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => continue,
            _ => { complete = false; continue; }
        }
        let Ok(canon_d) = fs::canonicalize(&dir) else { complete = false; continue; };
        if wctx.in_managed_cache(&canon_d) { continue; }
        let is_lex_alias = is_lex_alias_path(&dir, &canon_d, canon_root, &lex_root);
        if is_lex_alias && alias_seen_canon.contains(&canon_d) {
            match has_seen_cycle_reduction(&dir, canon_root, &lex_root, &seen_lex, &mut canon_cache, &mut popped) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(()) => { complete = false; break; }
            }
        }
        if !seen_lex.insert(dir.clone()) { continue; }
        seen.insert(canon_d.clone());
        if is_lex_alias { alias_seen_canon.insert(canon_d.clone()); }
        let Ok(raw) = fs::read_to_string(&manifest) else { complete = false; continue; };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else { complete = false; continue; };
        if let Some(name) = toml_pkg_name(&val) {
            let root = match canon_d.strip_prefix(canon_root) {
                Ok(rel) => PkgRoot::Workspace(norm_os_path(rel)),
                Err(_) => PkgRoot::External(canon_d.clone()),
            };
            let scope = map.entry(name.to_owned()).or_insert_with(|| PkgScope { roots: Vec::new(), complete: true });
            if !scope.roots.contains(&root) { scope.roots.push(root); }
            if scope.roots.len() > 1 { scope.complete = false; }
        }
        let mut bases = vec![dir.clone()];
        if canon_d != dir { bases.push(canon_d.clone()); }
        if lex_root != canon_root {
            for src in [&dir, &canon_d] {
                if let Ok(rel) = src.strip_prefix(canon_root) {
                    let lb = if rel.as_os_str().is_empty() { lex_root.clone() } else { lex_root.join(rel) };
                    if !bases.contains(&lb) { bases.push(lb); }
                }
            }
        }
        if let Ok(cm) = fs::canonicalize(&manifest) && let Some(mp) = cm.parent() {
            let mp = mp.to_path_buf();
            if !bases.contains(&mp) { bases.push(mp); }
        }
        if let Some(members) = val.get("workspace").and_then(|w| w.get("members")) {
            let Some(arr) = members.as_array() else { complete = false; break; };
            for item in arr {
                if !complete { break; }
                let Some(pat) = item.as_str() else { complete = false; continue; };
                if is_abs_dep_path(pat) || pat.contains(['?', '[', ']', '\\']) || pat.contains("**") {
                    complete = false;
                    continue;
                }
                let mut frontier = bases.clone();
                for seg in pat.split('/').filter(|s| !s.is_empty() && *s != ".") {
                    let mut next = Vec::new();
                    for d in frontier {
                        if !seg.contains('*') {
                            next.push(lex_resolve_checked(&d, seg, &mut canon_cache, &mut popped, &mut complete));
                            if !complete { break; }
                        } else {
                            match fs::canonicalize(&d) {
                                Ok(c) if c.starts_with(canon_root) => if let Ok(rd) = fs::read_dir(&d) {
                                    for entry in rd {
                                        let Ok(e) = entry else { complete = false; continue; };
                                        let p = e.path();
                                        match fs::metadata(&p) {
                                            Ok(m) if m.is_dir() && star_match(seg, &e.file_name().to_string_lossy()) => next.push(p),
                                            Ok(_) => {}
                                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                                            Err(_) => complete = false,
                                        }
                                        if next.len() >= 4096 { complete = false; break; }
                                    }
                                } else { complete = false; }
                                Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                                _ => complete = false,
                            }
                        }
                        if next.len() >= 4096 { complete = false; break; }
                    }
                    frontier = next;
                    if !complete { break; }
                }
                for d in frontier {
                    if !push_bounded(d.clone(), d, &seen_lex, &mut enqueued, &mut queue, &mut complete) { break; }
                }
            }
        }
        for b in &bases {
            if !collect_toml_path_deps(&val, b, &mut canon_cache, &mut popped, &mut complete, &mut |d, ok| push_bounded(d.clone(), d, &seen_lex, &mut enqueued, &mut queue, ok)) {
                break;
            }
            match find_workspace_owner(&val, b, &mut ws_anc_cache, &mut canon_cache, &mut popped, &mut complete) {
                Ok(owners) => for ws_dir in owners {
                    if !push_bounded(ws_dir.clone(), ws_dir, &seen_lex, &mut enqueued, &mut queue, &mut complete) { break; }
                }
                Err(()) => { complete = false; break; }
            }
        }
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
    let canon_norm = norm_os_path(canon_root);
    let canon_norm = canon_norm.trim_end_matches('/');
    // Map unit hashes to exact Cargo package names, record build-script hashes, and flag packages
    // with inconsistent build-script dependency presence (e.g. outer `build = false` + inner
    // `build.rs` sharing a target dir).
    let mut hash_to_pkg: HashMap<String, Option<String>> = HashMap::new();
    let mut build_script_hashes: HashSet<String> = HashSet::new();
    let mut has_run_bs: HashSet<String> = HashSet::new();
    let mut non_script_without_bs: HashSet<String> = HashSet::new();
    for (path, kind) in work {
        if !matches!(kind, CargoFileKind::FingerprintJson | CargoFileKind::Timestamp) { continue; }
        if let Some((pkg, hash)) = unit_pkg_and_hash_from_fingerprint(path) {
            if *kind == CargoFileKind::FingerprintJson
                && let Some(fname) = path.file_name().and_then(|n| n.to_str())
            {
                if fname.starts_with("build-script-") {
                    build_script_hashes.insert(hash.clone());
                } else if fname.starts_with("run-build-script-") {
                    has_run_bs.insert(pkg.clone());
                } else if let Ok(raw) = fs::read_to_string(path)
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                    && let Some(deps) = val.get("deps").and_then(Value::as_array)
                    && !deps.iter().any(|d| d.get(1).and_then(Value::as_str).is_some_and(|n| n.starts_with("build_script_")))
                {
                    non_script_without_bs.insert(pkg.clone());
                }
            }
            hash_to_pkg.entry(hash)
                .and_modify(|cur| { if cur.as_deref() != Some(pkg.as_str()) { *cur = None; } })
                .or_insert(Some(pkg));
        }
    }
    let ambiguous_pkgs: HashSet<String> = has_run_bs.into_iter().filter(|p| non_script_without_bs.contains(p)).collect();
    let (mut map, mut dir_pkgs) = (BTreeMap::<String, PkgScope>::new(), HashMap::<PathBuf, Option<(String, PkgRoot)>>::new());
    let (ws_has_manifest, mut ws_complete, seeded_dirs) = seed_workspace_pkg_roots(&ws_base, canon_root, wctx, &mut map);
    let (colliding_pkgs, repo_scan_complete) = if ws_has_manifest {
        scan_repo_other_cargo_manifests(canon_root, &seeded_dirs, wctx, cache_dir)
    } else {
        (HashSet::new(), true)
    };
    let mut abs_pkg_roots: HashMap<String, Vec<PkgRoot>> = HashMap::new();
    let mut abs_paths: HashSet<PathBuf> = HashSet::new();
    let mut unit_abs_proved: HashSet<String> = HashSet::new();
    let mut unit_deps: Vec<(String, Option<String>, bool, String)> = Vec::new();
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
    // Pass 1: gather positive per-package absolute-path evidence from ALL `.d` files
    // (including `<profile>/<name>.d` and `<triple>/<profile>/<name>.d`).
    // Any absolute workspace path outside `seeded_dirs` proves this target dir was built by another workspace.
    for (path, kind) in work {
        if *kind != CargoFileKind::DepInfo { continue; }
        let Ok(text) = fs::read_to_string(path) else { continue };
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
                let ar = abs_pkg_roots.entry(found_pkg.clone()).or_default();
                if !ar.contains(&found_root) { ar.push(found_root.clone()); }
                let scope = map.entry(found_pkg).or_insert_with(|| PkgScope { roots: Vec::new(), complete: ws_complete });
                if !scope.roots.contains(&found_root) { scope.roots.push(found_root); }
            }
            abs_paths.insert(cand);
            false
        });
        if let Some(pkg) = pkg { unit_deps.push((pkg, dep_hash, in_build_dir, text)); }
    }
    // Pass 2: verify each unit `.d` file against per-package absolute evidence, repo-wide
    // manifest uniqueness, and build-script presence consistency. Non-build-script relative paths
    // (such as `tests/*.rs`, `benches/*.rs`, or cross-profile `check`/`clippy`/`test` runs) are
    // accepted when they resolve inside an already proven root for `pkg` and the package name is
    // unique across the repository.
    for (pkg, dep_hash, in_build_dir, text) in unit_deps {
        let is_build_script_dep = in_build_dir || dep_hash.as_deref().is_some_and(|h| build_script_hashes.contains(h));
        let rel_blocked = !ws_has_manifest || !repo_scan_complete || colliding_pkgs.contains(&pkg) || ambiguous_pkgs.contains(&pkg);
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
                if is_build_script_dep && !abs_paths.contains(&cand) { return false; }
                if abs_paths.contains(&cand) { rel_proved = true; }
            }
            let dir = if cand.is_dir() { Some(cand.as_path()) } else { cand.parent() };
            if let Some(d) = dir
                && let Some((found_pkg, found_root)) = resolve_dir_pkg(d, canon_root, wctx.canon_cache, &mut dir_pkgs)
                && found_pkg == pkg
                && (is_abs || abs_pkg_roots.get(&pkg).is_some_and(|rs| rs.contains(&found_root)))
            {
                found_for_dep = true;
                if is_abs { found_abs = true; }
            }
            false
        });
        if found_abs && !saw_rel { unit_abs_proved.insert(pkg.clone()); }
        if (!found_for_dep && !is_build_script_dep) || (is_build_script_dep && saw_rel && !rel_proved) {
            map.entry(pkg).or_default().complete = false;
        }
    }
    for pkg in &ambiguous_pkgs {
        if !unit_abs_proved.contains(pkg) {
            map.entry(pkg.clone()).or_default().complete = false;
        }
    }
    for (pkg, scope) in &mut map {
        let needs_ws_unique = !unit_abs_proved.contains(pkg);
        if !ws_complete
            || !abs_pkg_roots.contains_key(pkg)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn ws_cache_shares_dir_ws_and_preblocked_sym_skips_excl_scan() {
        let tmp = std::env::temp_dir().join(format!("layr-watch-unit-{}", rand::random::<u64>()));
        let ws = tmp.join("ws");
        fs::create_dir_all(ws.join("real_ws")).unwrap();
        fs::write(ws.join("real_ws/Cargo.toml"), "[workspace]\nexclude = [\"examples\"]\n").unwrap();
        symlink("real_ws", ws.join("alias_a")).unwrap();
        symlink("real_ws", ws.join("alias_b")).unwrap();

        // 1. Two aliases to the same canonical workspace share one `Rc<DirWs>` while retaining distinct `SymKey`s.
        let mut ws_cache = WsCache::new();
        let mut canon_cache = CanonCache { map: HashMap::new(), bytes: 0 };
        let (dw_a, sk_a) = lookup_ws_dir(&ws.join("alias_a"), &mut ws_cache, &mut canon_cache).unwrap();
        let (dw_b, sk_b) = lookup_ws_dir(&ws.join("alias_b"), &mut ws_cache, &mut canon_cache).unwrap();
        let (dw_a, dw_b) = (dw_a.unwrap(), dw_b.unwrap());
        assert!(Rc::ptr_eq(&dw_a, &dw_b), "aliases to the same canonical workspace must share one Rc<DirWs>");
        assert_eq!(ws_cache.len(), 1);
        assert_ne!(sk_a, sk_b, "distinct aliases must retain distinct SymKeys");

        // 2. A symlink already present in `popped.owner_excl` starts pre-blocked in `find_workspace_owner`,
        // skipping disjoint exclusion scans and preserving `owner_excl`-only state (not demoting to `owner_plain`).
        fs::create_dir_all(ws.join("real_ws/crates/sub")).unwrap();
        symlink(".", ws.join("real_ws/crates/self")).unwrap();
        let sub_toml: toml::Value = toml::from_str("[package]\nname = \"sub\"\nversion = \"0.1.0\"\n").unwrap();
        let sym_path = ws.join("real_ws/crates/self");
        let sk_self = canon_sym_key(&sym_path, &mut canon_cache).unwrap().unwrap();
        let mut popped = PopTracker::default();
        popped.owner_excl.insert(sk_self.clone());
        let mut complete = true;
        let owners = find_workspace_owner(&sub_toml, &sym_path.join("sub"), &mut ws_cache, &mut canon_cache, &mut popped, &mut complete).unwrap();
        assert!(complete && owners == vec![ws.join("real_ws")]);
        assert!(popped.owner_excl.contains(&sk_self));
        assert!(!popped.owner_plain.contains(&sk_self), "pre-blocked owner_excl ancestor symlink must skip disjoint-exclude rescan");

        let sym_b = ws.join("real_ws/crates/sub_link");
        symlink("sub", &sym_b).unwrap();
        let sk_b_pkg = canon_sym_key(&sym_b, &mut canon_cache).unwrap().unwrap();
        popped.owner_excl.insert(sk_b_pkg.clone());
        let owners_b = find_workspace_owner(&sub_toml, &sym_b, &mut ws_cache, &mut canon_cache, &mut popped, &mut complete).unwrap();
        assert!(complete && owners_b == vec![ws.join("real_ws")]);
        assert!(!popped.owner_plain.contains(&sk_b_pkg), "pre-blocked owner_excl base symlink must skip disjoint-exclude rescan");

        let _ = fs::remove_dir_all(&tmp);
    }
}
