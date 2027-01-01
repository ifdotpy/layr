//! Unified compiler search-path adapter for Direct Mode (`layr-cc`).
//!
//! Uses the compiler's real search list (`-v`) and expanded include spellings (`-dI`) from the
//! same preprocessing invocation so system directories, `CPATH`/`C_INCLUDE_PATH`, quote-vs-angle
//! ordering, `#include_next` root indices, directory collisions, and Apple frameworks stay exact.
use super::{
    probes::{IncludeProbe, is_virt, is_virt_path, parse_line_marker},
    stat_tainted_during_prep,
};
use layr_objects::fsutil::FileStatKey;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env::temp_dir,
    ffi::{OsStr, OsString},
    fs::{Metadata, canonicalize, metadata, read_link, symlink_metadata},
    io::{
        Error as IoError,
        ErrorKind::{InvalidInput, NotADirectory, NotFound},
    },
    iter::once,
    path::{Component, Path, PathBuf},
    str::from_utf8,
    time::SystemTime,
};

/// Whether Direct Mode is supported for `args`.
/// Direct Mode requires `cfg!(unix)` because NTFS case-insensitive include lookup and Win32
/// file-ID tracking are not yet wired; Windows uses Preprocessed Mode cleanly.
pub(crate) fn supported(args: &[String]) -> bool {
    cfg!(unix)
        && args.iter().all(|raw| {
            let a = super::clang_cl::strip_clang_passthrough(raw).unwrap_or(raw);
            !matches!(a, "-I-" | "-imacros")
                && !a.starts_with("-iframeworkwithsysroot")
                && !a.starts_with("-isystem-after")
                && !raw.contains(['\r', '\n', '\0'])
        })
}

pub(crate) const TRACE_FLAGS: [&str; 2] = ["-v", "-dI"];

use TraceErr::{Retryable, Uncacheable};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TraceErr {
    Uncacheable,
    Retryable,
}

type Lookup<T> = Result<Option<T>, TraceErr>;

fn unc<T>(o: Option<T>) -> Result<T, TraceErr> {
    o.ok_or(Uncacheable)
}

fn io_trace_err(err: IoError) -> TraceErr {
    if matches!(err.kind(), NotADirectory | InvalidInput) { Uncacheable } else { Retryable }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Search {
    absent: Vec<PathBuf>,
    // `(dev, ino, is_dir)`. #import/#pragma once compare file identity, and directory
    // collision witnesses must fail if replaced by a regular file even with a reused inode.
    identities: BTreeMap<PathBuf, (u64, u64, bool)>,
    #[serde(skip)]
    absent_set: HashSet<OsString>,
    #[serde(skip)]
    seen_dirs: HashSet<OsString>,
    #[serde(skip)]
    pinned: HashMap<OsString, bool>,
}

fn identity(meta: &Metadata) -> (u64, u64) {
    let key = FileStatKey::of(meta);
    (key.dev, key.ino)
}

#[cfg_attr(test, derive(Debug))]
pub(crate) struct Root {
    path: PathBuf,
    framework: bool,
    quote_only: bool,
}

fn is_plain_rel(path: &Path) -> bool {
    path.components().all(|p| matches!(p, Component::Normal(_)))
}

/// Normalize `.` components lexically without resolving symlinks (e.g. `./gen/a.h` == `gen/a.h`).
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    path.components().filter(|c| *c != Component::CurDir).collect()
}

fn canon(path: &Path) -> Result<PathBuf, TraceErr> {
    canonicalize(path).map_err(io_trace_err)
}

fn canon_memo(
    path: &Path,
    memo: &mut HashMap<OsString, PathBuf>,
    f: impl FnOnce(&Path) -> Result<PathBuf, TraceErr>,
) -> Result<PathBuf, TraceErr> {
    if let Some(c) = memo.get(path.as_os_str()) {
        return Ok(c.clone());
    }
    let c = f(path)?;
    memo.insert(path.as_os_str().to_owned(), c.clone());
    Ok(c)
}

fn canon_marker(path: &Path, deps: &BTreeSet<PathBuf>) -> Result<PathBuf, TraceErr> {
    canonicalize(path).map_err(|e| if e.kind() == NotFound && !deps.contains(path) { Uncacheable } else { io_trace_err(e) })
}

fn path_tainted_during_prep(path: &Path, started: SystemTime) -> bool {
    let chk = |m: &Metadata| stat_tainted_during_prep(&FileStatKey::of(m), started, SystemTime::now());
    let Ok(m) = metadata(path) else { return true };
    if chk(&m) {
        return true;
    }
    let tmp = temp_dir();
    let ctmp = canonicalize(&tmp).ok();
    let stop = |a: &Path| a.as_os_str().is_empty() || a == Path::new("/") || a == tmp || ctmp.as_deref() == Some(a);
    let ancestors_tainted =
        |p: &Path| p.ancestors().take_while(|a| !stop(a)).any(|a| !symlink_metadata(a).is_ok_and(|am| !chk(&am)));
    for p in path.ancestors().take_while(|a| !stop(a)) {
        let Ok(am) = symlink_metadata(p) else { return true };
        if chk(&am) {
            return true;
        }
        if am.file_type().is_symlink() {
            let mut lp = p.to_path_buf();
            for hop in 0..=8 {
                if hop == 8 {
                    return true;
                }
                let Ok(tgt) = read_link(&lp) else { return true };
                let next = if tgt.is_absolute() { tgt } else { lp.parent().unwrap_or(Path::new(".")).join(tgt) };
                if ancestors_tainted(&next) {
                    return true;
                }
                let Ok(nm) = symlink_metadata(&next) else { return true };
                if chk(&nm) {
                    return true;
                }
                if !nm.file_type().is_symlink() {
                    break;
                }
                lp = next;
            }
        }
    }
    let Ok(cp) = canonicalize(path) else { return true };
    cp != path && ancestors_tainted(&cp)
}

impl Search {
    #[cfg(test)]
    pub(crate) fn absent_paths(&self) -> BTreeSet<PathBuf> {
        self.absent.iter().cloned().collect()
    }

    fn record_absent(&mut self, path: PathBuf) {
        if self.absent_set.insert(path.as_os_str().to_owned()) {
            self.absent.push(path);
        }
    }

    pub(crate) fn unchanged(&self) -> bool {
        self.absent.iter().all(|p| matches!(p.try_exists(), Ok(false)))
            && self.identities.iter().all(|(p, &(d, i, dir))| {
                metadata(p).is_ok_and(|m| identity(&m) == (d, i) && if dir { m.is_dir() } else { m.is_file() })
            })
    }

    fn stat(&mut self, path: &Path) -> Lookup<Metadata> {
        if self.absent_set.contains(path.as_os_str()) {
            return Ok(None);
        }
        match metadata(path) {
            Ok(m) => Ok(Some(m)),
            Err(e) if e.kind() == NotFound => {
                self.record_absent(path.into());
                Ok(None)
            }
            Err(e) => Err(io_trace_err(e)),
        }
    }

    fn pin_meta(&mut self, path: PathBuf, meta: &Metadata, dir: bool) -> Result<(), TraceErr> {
        if let Some(&w) = self.pinned.get(path.as_os_str()) {
            return if w == dir { Ok(()) } else { Err(Uncacheable) };
        }
        if if dir { !meta.is_dir() } else { !meta.is_file() } {
            return Err(Uncacheable);
        }
        let (dev, ino) = identity(meta);
        self.pinned.insert(path.as_os_str().to_owned(), dir);
        self.identities.insert(path, (dev, ino, dir));
        Ok(())
    }

    fn pin(&mut self, path: &Path, dir: bool) -> Result<(), TraceErr> {
        if let Some(&w) = self.pinned.get(path.as_os_str()) {
            return if w == dir { Ok(()) } else { Err(Uncacheable) };
        }
        let meta = self.stat(path)?.ok_or(Retryable)?;
        self.pin_meta(path.into(), &meta, dir)
    }

    fn roots(&mut self, cwd: &Path, stderr: &str) -> Result<Vec<Root>, TraceErr> {
        let (mut lines, mut ok) = (stderr.lines(), true);
        loop {
            let line = unc(lines.next())?;
            if line == "#include \"...\" search starts here:" {
                break;
            }
            if let Some((miss, inner)) = line
                .strip_prefix("ignoring nonexistent directory \"")
                .map(|r| (true, r))
                .or_else(|| line.strip_prefix("ignoring duplicate directory \"").map(|r| (false, r)))
                .and_then(|(m, r)| r.strip_suffix('"').map(|i| (m, i)))
            {
                if inner.contains('"') {
                    ok = false;
                    continue;
                }
                let p = normalize_lexical(&cwd.join(inner));
                if miss {
                    self.record_absent(p);
                } else {
                    self.pin(&p, true)?;
                }
            } else if line.contains("duplicates a system directory") {
                ok = false;
            }
        }
        let (mut res, mut quote_only) = (vec![], true);
        for line in lines {
            match line {
                "#include <...> search starts here:" if quote_only => quote_only = false,
                "End of search list." if !quote_only => return if ok { Ok(res) } else { Err(Uncacheable) },
                _ => {
                    let name = unc(line.strip_prefix(' '))?;
                    if name.ends_with(" (headermap)") || name.contains('"') {
                        ok = false;
                        continue;
                    }
                    let fw = name.strip_suffix(" (framework directory)");
                    if fw.is_some() && cwd.join(name).try_exists().map_err(io_trace_err)? {
                        ok = false;
                        continue;
                    }
                    let path = normalize_lexical(&cwd.join(fw.unwrap_or(name)));
                    self.pin(&path, true)?;
                    res.push(Root { path, framework: fw.is_some(), quote_only });
                }
            }
        }
        Err(Uncacheable)
    }

    fn probe_dir(&mut self, path: &Path) -> Lookup<()> {
        let Some(meta) = self.stat(path)? else { return Ok(None) };
        self.pin_meta(path.into(), &meta, true)?;
        Ok(Some(()))
    }

    fn has_header(&mut self, dir: &Path, relative: &Path) -> Lookup<()> {
        let mut path = dir.to_owned();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            if part == Component::CurDir {
                continue;
            }
            path.push(part);
            let inter = parts.peek().is_some();
            if inter && self.seen_dirs.contains(path.as_os_str()) {
                continue;
            }
            let Some(meta) = self.stat(&path)? else { return Ok(None) };
            if inter {
                if !meta.is_dir() {
                    return Err(Uncacheable); // ENOTDIR (e.g. `<version/opt.h>`).
                }
                self.seen_dirs.insert(path.as_os_str().to_owned());
            } else if meta.is_file() {
                self.pin_meta(path, &meta, false)?;
                return Ok(Some(()));
            } else {
                // Pin directory collisions (e.g. `<ios>` vs `src/ios/`).
                self.pin_meta(path, &meta, true)?;
                return Ok(None);
            }
        }
        Err(Uncacheable)
    }

    fn outermost_framework(path: &Path) -> Option<&Path> {
        path.ancestors().skip(1).filter(|a| a.extension() == Some(OsStr::new("framework"))).last()
    }

    fn probe_framework(&mut self, root: &Path, first: &str, tail: &Path, is_subframework: bool) -> Lookup<Option<PathBuf>> {
        let bundle = root.join(format!("{first}.framework"));
        if self.probe_dir(&bundle)?.is_none() {
            return Ok(None);
        }
        if self.stat(&bundle.join(".system_framework"))?.is_some() {
            return Err(Uncacheable);
        }
        if is_subframework && self.stat(&bundle.join("Frameworks"))?.is_some() {
            return Err(Uncacheable);
        }
        for sub in ["Headers", "PrivateHeaders"] {
            let dir = bundle.join(sub);
            if self.probe_dir(&dir)?.is_some() && self.has_header(&dir, tail)?.is_some() {
                return Ok(Some(Some(dir.join(tail))));
            }
        }
        Ok(Some(None))
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_from(
        &mut self,
        roots: &[Root],
        start_idx: usize,
        origin: Option<&Path>,
        include_stack: &[PathBuf],
        is_quoted: bool,
        msvc_include: bool,
        name: &Path,
    ) -> Lookup<(PathBuf, Option<i32>)> {
        if matches!(name.components().next(), Some(Component::RootDir | Component::Prefix(_))) {
            return Err(Uncacheable);
        }
        let is_plain = is_plain_rel(name);
        let mut checked = Vec::new();
        let ancestors = (msvc_include && is_quoted).then(|| include_stack.iter().rev().filter_map(|p| p.parent()));
        for dir in origin.into_iter().chain(ancestors.into_iter().flatten()) {
            if checked.contains(&dir) {
                continue;
            }
            if self.has_header(dir, name)?.is_some() {
                return Ok(Some((dir.join(name), None)));
            }
            checked.push(dir);
        }
        let mut parts = name.components();
        let first = is_plain.then(|| parts.next().and_then(|c| c.as_os_str().to_str())).flatten();
        let tail = parts.as_path();
        let fw_target = first.filter(|_| !tail.as_os_str().is_empty());
        let mut bound = false;
        for (idx, root) in roots.iter().enumerate().skip(start_idx) {
            if root.quote_only && !is_quoted {
                continue;
            }
            if !root.framework {
                if self.has_header(&root.path, name)?.is_some() {
                    return Ok(Some((root.path.join(name), Some(idx as i32))));
                }
            } else if let Some(first) = fw_target
                && !bound
                && let Some(hit) = self.probe_framework(&root.path, first, tail, false)?
            {
                bound = true;
                if let Some(p) = hit {
                    return Ok(Some((p, Some(idx as i32))));
                }
            }
        }
        if let Some(first) = fw_target {
            let mut seen_outer = Vec::new();
            for inc in include_stack.iter().rev() {
                let Some(outer) = Self::outermost_framework(inc) else { continue };
                if seen_outer.contains(&outer) {
                    continue;
                }
                seen_outer.push(outer);
                if self.stat(&outer.join(".system_framework"))?.is_some() {
                    return Err(Uncacheable);
                }
                let fw_dir = outer.join("Frameworks");
                if self.probe_dir(&fw_dir)?.is_some()
                    && let Some(Some(p)) = self.probe_framework(&fw_dir, first, tail, true)?
                {
                    return Ok(Some((p, Some(-2))));
                }
            }
        }
        Ok(None)
    }
}

/// Transient compiler search state used during lookup to resolve literal `__has_include` probes
/// and verify `-dI` vs `-MD` before finalizing `Search`.
#[cfg_attr(test, derive(Debug))]
pub(crate) struct TraceState {
    search: Search,
    roots: Vec<Root>,
    seen: HashSet<OsString>,
    probed: HashSet<OsString>,
    dependencies: BTreeSet<PathBuf>,
    deps_canon: HashSet<OsString>,
    header_roots: HashMap<OsString, i32>,
    msvc_include: bool,
    prep_started: Option<SystemTime>,
    tainted_probes: Vec<(PathBuf, FileStatKey, FileStatKey)>,
}

impl TraceState {
    pub(crate) fn into_search(self) -> Search {
        self.search
    }

    /// Resolve one literal `__has_include` / `__has_include_next` probe using its exact include
    /// stack, recording absent-path probes and any matched file in `probed` and `search`.
    pub(crate) fn record_probe(&mut self, probe: &IncludeProbe) -> Result<(), TraceErr> {
        let file = unc(probe.include_stack.last())?;
        let name = Path::new(&probe.name);
        if !is_plain_rel(name) || (probe.is_next && probe.is_quoted && self.msvc_include) {
            return Err(Uncacheable);
        }
        let (start_idx, origin) = if probe.is_next {
            match self.header_roots.get(canon(file)?.as_os_str()).copied() {
                Some(i) if i >= 0 => (i as usize + 1, None),
                Some(-1) => (0, probe.is_quoted.then(|| file.parent()).flatten()),
                _ => return Err(Uncacheable),
            }
        } else {
            (0, if probe.is_quoted { Some(unc(file.parent())?) } else { None })
        };
        if let Some((path, _)) = self.search.resolve_from(
            &self.roots,
            start_idx,
            origin,
            &probe.include_stack,
            probe.is_quoted,
            self.msvc_include,
            name,
        )? {
            let norm = normalize_lexical(&path);
            if !self.dependencies.contains(&norm) && self.prep_started.is_some_and(|t| path_tainted_during_prep(&path, t)) {
                let (Ok(m), Ok(lm)) = (metadata(&path), symlink_metadata(&path)) else {
                    return Err(Retryable);
                };
                self.tainted_probes.push((path.clone(), FileStatKey::of(&m), FileStatKey::of(&lm)));
            }
            self.search.pin(&path, false)?;
            self.probed.insert(norm.into_os_string());
        }
        Ok(())
    }

    /// Re-verify probes that hit an existing non-dependency file under a tainted path/ancestor.
    /// If a fresh dependency pass matches `self.dependencies` and every probed file/link stat is
    /// unchanged across the pass, the probe was genuinely inactive (e.g. parallel in-tree `-o s.o`).
    pub(crate) fn verify_tainted_probes(&self, recheck: impl FnOnce() -> Option<BTreeSet<PathBuf>>) -> Result<(), TraceErr> {
        if self.tainted_probes.is_empty() {
            return Ok(());
        }
        let Some(fresh_deps) = recheck() else {
            return Err(Retryable);
        };
        if fresh_deps != self.dependencies {
            return Err(Retryable);
        }
        for (path, before_meta, before_link) in &self.tainted_probes {
            let (Ok(m), Ok(lm)) = (metadata(path), symlink_metadata(path)) else {
                return Err(Retryable);
            };
            if FileStatKey::of(&m) != *before_meta || FileStatKey::of(&lm) != *before_link {
                return Err(Retryable);
            }
        }
        Ok(())
    }

    /// Verify every `-dI` include is in `-MD` and every `-MD` dependency is accounted for by
    /// `-dI`, forced `-include`, metadata deps, or a literal `__has_include` probe, then pin all.
    pub(crate) fn finish(mut self) -> Result<Search, TraceErr> {
        let mut memo = HashMap::new();
        let mut cs = |ps: &HashSet<OsString>| {
            ps.iter()
                .map(|p| canon_memo(Path::new(p), &mut memo, canon).map(PathBuf::into_os_string))
                .collect::<Result<HashSet<_>, _>>()
        };
        let (seen, deps, probed) = (cs(&self.seen)?, &self.deps_canon, cs(&self.probed)?);
        if !seen.is_subset(deps) || !deps.iter().all(|d| seen.contains(d) || probed.contains(d)) {
            return Err(Uncacheable);
        }
        for p in &self.dependencies {
            self.search.pin(p, false)?;
        }
        Ok(self.search)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn trace(
    cwd: &Path,
    input: &Path,
    deps: &[String],
    stdout: &[u8],
    stderr: &[u8],
    sdk: Option<&str>,
    isysroot: Option<&Path>,
    content_paths: &[PathBuf],
    prep_started: Option<SystemTime>,
    msvc_include: bool,
) -> Result<TraceState, TraceErr> {
    let mut search = Search::default();
    // An absent SDKROOT can be ignored without any diagnostic from the driver.
    if let Some(root) = sdk.map(Path::new).filter(|p| p.is_absolute()) {
        search.probe_dir(root)?;
    }
    let stderr_str = from_utf8(stderr).map_err(|_| Uncacheable)?;
    let is_clang = stderr_str.contains("clang -cc1") || stderr_str.contains("clang version ");
    let msvc_include = msvc_include
        || (is_clang
            && stderr_str.lines().any(|l| l.contains("-cc1") && l.split_whitespace().any(|t| t == "-fms-compatibility")));
    let roots = search.roots(cwd, stderr_str)?;
    let memo = RefCell::new(HashMap::new());
    let cm = |p: &Path| canon_memo(p, &mut memo.borrow_mut(), canon);
    let dependencies: BTreeSet<_> = deps.iter().map(|p| normalize_lexical(&cwd.join(p))).collect();
    let deps_canon: HashSet<_> = dependencies.iter().map(|p| cm(p).map(PathBuf::into_os_string)).collect::<Result<_, _>>()?;
    let (mut seen, mut header_roots) = (HashSet::new(), HashMap::new());
    // Clang emits SDKSettings.json and content-flagged config files in `-MD` without `-dI` lines.
    // The SDK root may come from an explicit `-isysroot` flag or the driver's implicit `-cc1 -isysroot`.
    let mut toks = stderr_str.split_whitespace();
    let imp = toks.find(|&t| t == "-isysroot").and_then(|_| toks.next()).map(|s| cwd.join(s.trim_matches('"')));
    for p in isysroot
        .map(PathBuf::from)
        .into_iter()
        .chain(imp)
        .map(|s| s.join("SDKSettings.json"))
        .chain(content_paths.iter().cloned())
        .map(|p| normalize_lexical(&p))
    {
        match canonicalize(&p) {
            Ok(c) if deps_canon.contains(c.as_os_str()) => {
                search.pin(&p, false)?;
                seen.insert(p.into_os_string());
            }
            Err(e) if e.kind() != NotFound => return Err(io_trace_err(e)),
            _ => {}
        }
    }
    let mut record_seen = |resolved: PathBuf, idx: Option<i32>| -> Result<PathBuf, TraceErr> {
        let norm = normalize_lexical(&resolved);
        let code = idx.unwrap_or(-1);
        header_roots
            .entry(cm(&norm)?.into_os_string())
            .and_modify(|p| {
                if *p != code {
                    *p = -2;
                }
            })
            .or_insert(code);
        seen.insert(norm.as_os_str().to_owned());
        Ok(norm)
    };
    let main_input = record_seen(cwd.join(input), None)?;
    let same_marker = |a: &Path, b: &Path| -> Result<bool, TraceErr> {
        Ok(a.as_os_str() == b.as_os_str()
            || cm(a)?.as_os_str() == canon_memo(b, &mut memo.borrow_mut(), |p| canon_marker(p, &dependencies))?.as_os_str())
    };
    let mut stack = vec![(main_input, None)];
    let mut pending_root: Option<(PathBuf, Option<i32>)> = None;
    for line in from_utf8(stdout).map_err(|_| Uncacheable)?.lines() {
        let Some(directive) = line.strip_prefix('#') else { continue };
        if let Some(marker) = directive.strip_prefix(' ')
            && marker.starts_with(|c: char| c.is_ascii_digit())
        {
            let (file, kind) = unc(parse_line_marker(marker))?;
            let virt = is_virt(file);
            let fpath = if virt { PathBuf::from(file) } else { normalize_lexical(&cwd.join(file)) };
            match kind {
                Some("1") => {
                    let r_idx = if !is_clang
                        && pending_root.is_none()
                        && stack.len() == 1
                        && fpath.file_name() == Some(OsStr::new("stdc-predef.h"))
                    {
                        let (resolved, idx) =
                            unc(search.resolve_from(&roots, 0, None, &[], false, false, Path::new("stdc-predef.h"))?)?;
                        if !same_marker(&resolved, &fpath)? {
                            return Err(Uncacheable);
                        }
                        record_seen(resolved, idx)?;
                        idx
                    } else if !virt {
                        match pending_root.take() {
                            Some(p) if same_marker(&p.0, &fpath)? => p.1,
                            Some(p) if prep_started.is_some_and(|t| path_tainted_during_prep(&p.0, t)) => {
                                return Err(Retryable);
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    stack.push((fpath.clone(), r_idx));
                }
                Some("2") => {
                    unc(stack.pop())?;
                }
                _ => {}
            }
            if !is_clang && virt && stack.len() == 1 {
                continue;
            }
            let top = &unc(stack.last())?.0;
            if if virt { top != &fpath } else { !same_marker(top, &fpath)? } {
                return Err(Uncacheable);
            }
        } else if let Some(inc) = directive.strip_suffix(" /* clang -E -dI */").or_else(|| (!is_clang).then_some(directive)) {
            let (is_next, spelling) = if let Some(s) = inc.strip_prefix("include_next ") {
                (true, s)
            } else if let Some(s) = inc.strip_prefix("include ").or_else(|| inc.strip_prefix("import ")) {
                (false, s)
            } else if inc.starts_with("include") || inc.starts_with("import") {
                return Err(Uncacheable);
            } else {
                continue;
            };
            let (is_quoted, raw_name) = if let Some(n) = spelling.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                (false, n)
            } else {
                (true, unc(spelling.strip_prefix('"').and_then(|s| s.strip_suffix('"')))?)
            };
            if is_next && is_quoted && msvc_include {
                return Err(Uncacheable);
            }
            let inc_stack: Vec<_> = stack.iter().filter(|(p, _)| !is_virt_path(p)).map(|(p, _)| p.clone()).collect();
            let (parent_path, parent_idx) = unc(stack.last())?;
            let parent_virt = is_virt_path(parent_path);
            let (start_idx, origin) = if parent_virt {
                (0, is_quoted.then_some(cwd))
            } else if is_next && let Some(i) = *parent_idx {
                if i < 0 {
                    return Err(Uncacheable);
                }
                (i as usize + 1, None)
            } else {
                if !is_next && is_quoted {
                    let extra = if msvc_include { inc_stack.as_slice() } else { &[] };
                    for p in once(parent_path).chain(extra) {
                        if !deps_canon.contains(cm(p)?.as_os_str()) {
                            return Err(Uncacheable);
                        }
                    }
                }
                (0, is_quoted.then(|| parent_path.parent()).flatten())
            };
            let resolved_opt =
                search.resolve_from(&roots, start_idx, origin, &inc_stack, is_quoted, msvc_include, Path::new(raw_name))?;
            let (resolved, root_idx) = match resolved_opt {
                Some(pair) => pair,
                None if !dependencies.iter().all(|p| p.exists()) => return Err(Retryable),
                None => return Err(Uncacheable),
            };
            let eff_root = root_idx.or(*parent_idx);
            let norm = record_seen(resolved, eff_root)?;
            pending_root = Some((norm, eff_root));
        } else if directive.starts_with("include") || directive.starts_with("import") {
            return Err(Uncacheable);
        }
    }
    if stack.len() != 1 {
        return Err(Uncacheable);
    }
    search.seen_dirs.clear();
    Ok(TraceState {
        search,
        roots,
        seen,
        probed: HashSet::new(),
        dependencies,
        deps_canon,
        header_roots,
        msvc_include,
        prep_started,
        tainted_probes: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn unobservable_arg_queries_are_rejected() {
        for arg in ["-I-", "-imacros", "-iframeworkwithsysroot", "-isystem-after", "-DFOO=a\nb", "-DFOO=a\0b"] {
            assert!(!supported(&[arg.into()]), "expected rejection for {arg:?}");
        }
        assert_eq!(supported(&["-include".into(), "gen/abi_stamp.h".into()]), cfg!(unix));
        assert_eq!(supported(&["-D__DATE__=".into(), "-D_LIBCPP_CONSTINIT=constinit".into()]), cfg!(unix));
    }

    #[test]
    fn one_missing_bundle_probe_for_many_headers() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-search-{}", rand::random::<u64>()));
        fs::create_dir_all(cwd.join("early")).unwrap();
        fs::create_dir_all(cwd.join("late/Foo.framework/Headers")).unwrap();
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n early (framework directory)\n late (framework directory)\nEnd of search list.\n";
        fs::write(cwd.join("input.c"), []).unwrap();
        let mut deps = vec!["input.c".to_string()];
        let mut trace_text = String::new();
        for n in 0..100 {
            let path = format!("late/Foo.framework/Headers/{n}.h");
            fs::write(cwd.join(&path), []).unwrap();
            deps.push(path);
            trace_text.push_str(&format!("#include <Foo/{n}.h> /* clang -E -dI */\n"));
        }
        let input = Path::new("input.c");
        let run = |txt: &[u8], d: &[u8], sdk: Option<&str>| {
            trace(&cwd, input, &deps, txt, d, sdk, None, &[], None, false).ok()?.finish().ok()
        };
        let search = run(trace_text.as_bytes(), dirs, None).unwrap();
        assert_eq!(
            search.absent_paths(),
            BTreeSet::from([cwd.join("early/Foo.framework"), cwd.join("late/Foo.framework/.system_framework"),])
        );
        assert!(search.unchanged());
        assert!(run(b"", dirs, None).is_none());
        assert!(run(trace_text.as_bytes(), b"", None).is_none());
        let sdk = cwd.join("sdk").display().to_string();
        let absent_sdk = run(trace_text.as_bytes(), dirs, Some(&sdk)).unwrap();
        fs::create_dir(&sdk).unwrap();
        assert!(!absent_sdk.unchanged());
        let present_sdk = run(trace_text.as_bytes(), dirs, Some(&sdk)).unwrap();
        fs::remove_dir(&sdk).unwrap();
        assert!(!present_sdk.unchanged());

        fs::create_dir(cwd.join("early (framework directory)")).unwrap();
        assert!(run(trace_text.as_bytes(), dirs, None).is_none());
        fs::create_dir(cwd.join("early/Foo.framework")).unwrap();
        assert!(!search.unchanged());
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn traces_include_next_and_forced_include_with_shadow_invalidation() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-inext-{}", rand::random::<u64>()));
        for d in ["r1", "r2", "r3", "gen"] {
            fs::create_dir_all(cwd.join(d)).unwrap();
        }
        fs::write(cwd.join("input.cc"), []).unwrap();
        fs::write(cwd.join("gen/stamp.h"), []).unwrap();
        fs::write(cwd.join("r1/stdint.h"), []).unwrap();
        fs::write(cwd.join("r3/stdint.h"), []).unwrap();
        let dirs =
            b"#include \"...\" search starts here:\n#include <...> search starts here:\n r1\n r2\n r3\nEnd of search list.\n";
        let trace_text = concat!(
            "# 1 \"input.cc\"\n",
            "# 1 \"<built-in>\" 1\n",
            "# 1 \"<command line>\" 1\n",
            "# 1 \"<built-in>\" 2\n",
            "#include \"gen/stamp.h\" /* clang -E -dI */\n",
            "# 1 \"./gen/stamp.h\" 1\n",
            "# 2 \"<built-in>\" 2\n",
            "# 1 \"input.cc\" 2\n",
            "#include <stdint.h> /* clang -E -dI */\n",
            "# 1 \"r1/stdint.h\" 1\n",
            "#include_next <stdint.h> /* clang -E -dI */\n",
            "# 1 \"r3/stdint.h\" 1\n",
            "# 2 \"r1/stdint.h\" 2\n",
            "# 2 \"input.cc\" 2\n",
        );
        let deps = vec!["input.cc".to_string(), "gen/stamp.h".to_string(), "r1/stdint.h".to_string(), "r3/stdint.h".to_string()];
        let st = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false)
            .expect("include_next + forced -include should trace cleanly");
        let search = st.finish().expect("include_next + forced -include should finish cleanly");
        assert!(search.absent.contains(&cwd.join("r2/stdint.h")));
        assert!(search.unchanged());
        fs::write(cwd.join("r2/stdint.h"), []).unwrap();
        assert!(!search.unchanged(), "adding r2/stdint.h must invalidate #include_next trace");
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn finish_accepts_active_and_inactive_probes_and_rejects_unexplained_dep() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-probes-{}", rand::random::<u64>()));
        fs::create_dir_all(cwd.join("inc")).unwrap();
        let input = cwd.join("input.cc");
        let active = cwd.join("inc/active.h");
        let inactive = cwd.join("inc/inactive.h");
        let extra = cwd.join("inc/extra.h");
        for f in [&input, &active, &inactive, &extra] {
            fs::write(f, []).unwrap();
        }
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n inc\nEnd of search list.\n";
        let trace_text = b"# 1 \"input.cc\"\n";
        let active_probe =
            IncludeProbe { is_next: false, is_quoted: false, name: "active.h".into(), include_stack: vec![input.clone()] };
        let inactive_probe =
            IncludeProbe { is_next: false, is_quoted: false, name: "inactive.h".into(), include_stack: vec![input.clone()] };

        let deps = vec!["input.cc".to_string(), "inc/active.h".to_string()];
        let mut st = trace(&cwd, Path::new("input.cc"), &deps, trace_text, dirs, None, None, &[], None, false).unwrap();
        st.record_probe(&active_probe).unwrap();
        st.record_probe(&inactive_probe).unwrap();
        let search = st.finish().expect("active and inactive probes should finish cleanly");
        assert!(search.unchanged());
        fs::remove_file(&inactive).unwrap();
        assert!(!search.unchanged(), "deleting pinned inactive-branch probe must invalidate trace");
        fs::write(&inactive, []).unwrap();

        let deps_extra = vec!["input.cc".to_string(), "inc/active.h".to_string(), "inc/extra.h".to_string()];
        let mut st_extra =
            trace(&cwd, Path::new("input.cc"), &deps_extra, trace_text, dirs, None, None, &[], None, false).unwrap();
        st_extra.record_probe(&active_probe).unwrap();
        assert!(st_extra.finish().is_err(), "unexplained dep in -MD must fail closed");
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn directory_collision_pins_dir_and_continues_search() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-dircoll-{}", rand::random::<u64>()));
        fs::create_dir_all(cwd.join("r1/ios")).unwrap();
        fs::create_dir_all(cwd.join("r2")).unwrap();
        fs::write(cwd.join("input.cc"), []).unwrap();
        fs::write(cwd.join("r2/ios"), []).unwrap();
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n r1\n r2\nEnd of search list.\n";
        let trace_text =
            concat!("# 1 \"input.cc\"\n", "#include <ios> /* clang -E -dI */\n", "# 1 \"r2/ios\" 1\n", "# 2 \"input.cc\" 2\n",);
        let deps = vec!["input.cc".to_string(), "r2/ios".to_string()];
        let st = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false)
            .expect("directory matching header name in r1 should trace cleanly");
        let mut search = st.finish().expect("directory matching header name in r1 should continue to r2/ios");
        assert!(search.unchanged());
        fs::remove_dir(cwd.join("r1/ios")).unwrap();
        fs::write(cwd.join("r1/ios"), []).unwrap();
        assert!(!search.unchanged(), "replacing r1/ios dir with a file must invalidate trace");
        // Verify file-vs-dir type mismatch fails even if (dev, ino) matches (inode reuse on Linux).
        let meta = fs::metadata(cwd.join("r1/ios")).unwrap();
        let (dev, ino) = identity(&meta);
        search.identities.insert(cwd.join("r1/ios"), (dev, ino, true));
        assert!(!search.unchanged(), "same (dev, ino) with dir->file type change must still invalidate");
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn relative_parent_include_resolves_across_roots_and_pins_earlier_absent() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-relroot-{}", rand::random::<u64>()));
        for d in ["dir1/r1", "dir2/r2", "dir2/shared", "sub"] {
            fs::create_dir_all(cwd.join(d)).unwrap();
        }
        fs::write(cwd.join("sub/input.cc"), []).unwrap();
        fs::write(cwd.join("dir2/shared/cfg.h"), []).unwrap();
        let dirs =
            b"#include \"...\" search starts here:\n#include <...> search starts here:\n dir1/r1\n dir2/r2\nEnd of search list.\n";
        let trace_text = concat!(
            "# 1 \"sub/input.cc\"\n",
            "#include \"../shared/cfg.h\" /* clang -E -dI */\n",
            "# 1 \"dir2/r2/../shared/cfg.h\" 1\n",
            "# 2 \"sub/input.cc\" 2\n",
        );
        let deps = vec!["sub/input.cc".to_string(), "dir2/shared/cfg.h".to_string()];
        let st = trace(&cwd, Path::new("sub/input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false)
            .expect("relative ../ include should trace cleanly");
        let search = st.finish().expect("relative ../ include should resolve across non-framework roots");
        assert!(search.unchanged());
        fs::create_dir_all(cwd.join("dir1/shared")).unwrap();
        fs::write(cwd.join("dir1/shared/cfg.h"), []).unwrap();
        assert!(!search.unchanged(), "creating shadowing dir1/shared/cfg.h must invalidate trace");
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn gcc_trace_and_unknown_or_ambiguous_root_fail_closed() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-gcc-{}", rand::random::<u64>()));
        for d in ["sys", "inc/sub"] {
            fs::create_dir_all(cwd.join(d)).unwrap();
        }
        fs::write(cwd.join("main.c"), []).unwrap();
        fs::write(cwd.join("sys/stdc-predef.h"), []).unwrap();
        fs::write(cwd.join("inc/ver"), "not a dir").unwrap();
        fs::write(cwd.join("inc/sub/h.h"), []).unwrap();
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n inc\n inc/sub\n sys\nEnd of search list.\n";
        let gcc_stdout = concat!(
            "# 0 \"main.c\"\n",
            "# 0 \"<built-in>\"\n",
            "# 0 \"<command-line>\"\n",
            "# 1 \"sys/stdc-predef.h\" 1\n",
            "# 0 \"<command-line>\" 2\n",
            "# 1 \"main.c\"\n",
            "#include <sub/h.h>\n",
            "# 1 \"inc/sub/h.h\" 1\n",
            "# 2 \"main.c\" 2\n",
            "#include <h.h>\n",
            "# 1 \"inc/sub/h.h\" 1\n",
            "# 3 \"main.c\" 2\n",
        );
        let deps = vec!["main.c".to_string(), "sys/stdc-predef.h".to_string(), "inc/sub/h.h".to_string()];
        let mut st = trace(&cwd, Path::new("main.c"), &deps, gcc_stdout.as_bytes(), dirs, None, None, &[], None, false)
            .expect("GCC -E -v -dI trace with stdc-predef.h should succeed");
        // ENOTDIR `<ver/opt.h>` fails closed as Uncacheable (never collapsed to Absent).
        let enotdir =
            IncludeProbe { is_next: false, is_quoted: false, name: "ver/opt.h".into(), include_stack: vec![cwd.join("main.c")] };
        assert_eq!(st.record_probe(&enotdir), Err(TraceErr::Uncacheable));
        // Header included through two different roots marks root Ambiguous for __has_include_next.
        let ambig =
            IncludeProbe { is_next: true, is_quoted: false, name: "opt.h".into(), include_stack: vec![cwd.join("inc/sub/h.h")] };
        assert_eq!(st.record_probe(&ambig), Err(TraceErr::Uncacheable));
        assert!(st.finish().is_ok());
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn subframework_probes_and_nested_system_framework_and_retryable_io() {
        let cwd = std::env::temp_dir().join(format!("layr-cc-subfw-{}", rand::random::<u64>()));
        fs::create_dir_all(cwd.join("fw/Foo.framework/Headers")).unwrap();
        fs::create_dir_all(cwd.join("plain")).unwrap();
        fs::write(cwd.join("main.c"), []).unwrap();
        let foo_h = cwd.join("fw/Foo.framework/Headers/Foo.h");
        let plain_h = cwd.join("plain/p.h");
        fs::write(&foo_h, []).unwrap();
        fs::write(&plain_h, []).unwrap();
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n plain\n fw (framework directory)\nEnd of search list.\n";
        let trace_text = concat!(
            "# 1 \"main.c\"\n",
            "#include <Foo/Foo.h> /* clang -E -dI */\n",
            "# 1 \"fw/Foo.framework/Headers/Foo.h\" 1\n",
            "# 2 \"main.c\" 2\n",
        );
        let deps = vec!["main.c".to_string(), "fw/Foo.framework/Headers/Foo.h".to_string()];
        let probe = IncludeProbe {
            is_next: false,
            is_quoted: false,
            name: "Bar/opt.h".into(),
            include_stack: vec![cwd.join("main.c"), foo_h.clone()],
        };

        // Absent Foo.framework/Frameworks invalidates once subframework header is created.
        let mut st = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false).unwrap();
        st.record_probe(&probe).unwrap();
        let search = st.finish().unwrap();
        assert!(search.unchanged());
        fs::create_dir_all(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Headers")).unwrap();
        assert!(!search.unchanged(), "creating Foo.framework/Frameworks must invalidate absent probe");

        // Existing Frameworks dir without Bar.framework resolves via plain header on include_stack.
        fs::write(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Headers/opt.h"), []).unwrap();
        let plain_probe = IncludeProbe {
            is_next: false,
            is_quoted: false,
            name: "Bar/opt.h".into(),
            include_stack: vec![cwd.join("main.c"), foo_h.clone(), plain_h.clone()],
        };
        let mut st2 = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false).unwrap();
        st2.record_probe(&plain_probe).unwrap();
        assert!(st2.finish().unwrap().unchanged());

        // .system_framework inside enclosing or subframework fails closed as Uncacheable.
        fs::write(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/.system_framework"), []).unwrap();
        let mut st3 = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false).unwrap();
        assert_eq!(st3.record_probe(&probe), Err(TraceErr::Uncacheable));
        fs::remove_file(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/.system_framework")).unwrap();

        // Subframework containing its own Frameworks/ dir fails closed as Uncacheable.
        fs::create_dir_all(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Frameworks")).unwrap();
        let mut st_deep =
            trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[], None, false).unwrap();
        assert_eq!(st_deep.record_probe(&probe), Err(TraceErr::Uncacheable));
        fs::remove_dir(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Frameworks")).unwrap();

        // Headermap search entry fails closed as Uncacheable (not Retryable).
        let hmap_dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n foo.hmap (headermap)\nEnd of search list.\n";
        assert_eq!(
            trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), hmap_dirs, None, None, &[], None, false).err(),
            Some(TraceErr::Uncacheable)
        );

        // Nested A.framework/Frameworks/B.framework/Headers/B.h sees sibling C.framework (outermost wins).
        fs::create_dir_all(cwd.join("fw/A.framework/Headers")).unwrap();
        fs::create_dir_all(cwd.join("fw/A.framework/Frameworks/B.framework/Headers")).unwrap();
        fs::create_dir_all(cwd.join("fw/A.framework/Frameworks/C.framework/Headers")).unwrap();
        let a_h = cwd.join("fw/A.framework/Headers/A.h");
        let b_h = cwd.join("fw/A.framework/Frameworks/B.framework/Headers/B.h");
        let c_opt = cwd.join("fw/A.framework/Frameworks/C.framework/Headers/opt.h");
        fs::write(&a_h, []).unwrap();
        fs::write(&b_h, []).unwrap();
        fs::write(&c_opt, []).unwrap();
        let n_trace = concat!(
            "# 1 \"main.c\"\n",
            "#include <A/A.h> /* clang -E -dI */\n",
            "# 1 \"fw/A.framework/Headers/A.h\" 1\n",
            "#include <B/B.h> /* clang -E -dI */\n",
            "# 1 \"fw/A.framework/Frameworks/B.framework/Headers/B.h\" 1\n",
            "#include <C/opt.h> /* clang -E -dI */\n",
            "# 1 \"fw/A.framework/Frameworks/C.framework/Headers/opt.h\" 1\n",
            "# 2 \"fw/A.framework/Frameworks/B.framework/Headers/B.h\" 2\n",
            "# 2 \"fw/A.framework/Headers/A.h\" 2\n",
            "# 2 \"main.c\" 2\n",
        );
        let n_deps = vec![
            "main.c".into(),
            "fw/A.framework/Headers/A.h".into(),
            "fw/A.framework/Frameworks/B.framework/Headers/B.h".into(),
            "fw/A.framework/Frameworks/C.framework/Headers/opt.h".into(),
        ];
        let n_st = trace(&cwd, Path::new("main.c"), &n_deps, n_trace.as_bytes(), dirs, None, None, &[], None, false).unwrap();
        assert!(n_st.finish().unwrap().unchanged());

        // Transient shadow created after prep_started returns Retryable, not Uncacheable.
        let before = SystemTime::now() - std::time::Duration::from_secs(5);
        fs::create_dir_all(cwd.join("s1")).unwrap();
        fs::create_dir_all(cwd.join("s2")).unwrap();
        fs::write(cwd.join("s1/x.h"), []).unwrap();
        fs::write(cwd.join("s2/x.h"), []).unwrap();
        let s_dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n s1\n s2\nEnd of search list.\n";
        let s_trace =
            concat!("# 1 \"main.c\"\n", "#include <x.h> /* clang -E -dI */\n", "# 1 \"s2/x.h\" 1\n", "# 2 \"main.c\" 2\n",);
        let s_deps = vec!["main.c".to_string(), "s2/x.h".to_string()];
        assert_eq!(
            trace(&cwd, Path::new("main.c"), &s_deps, s_trace.as_bytes(), s_dirs, None, None, &[], Some(before), false).err(),
            Some(TraceErr::Retryable)
        );

        // P2-12: transient IO error inside trace returns Retryable, not Uncacheable.
        let missing_deps = vec!["main.c".to_string(), "does/not/exist.h".to_string()];
        assert_eq!(
            trace(&cwd, Path::new("main.c"), &missing_deps, b"# 1 \"main.c\"\n", dirs, None, None, &[], None, false).err(),
            Some(TraceErr::Retryable)
        );

        // P2-7: MSVC target searches every ancestor includer directory on include_stack.
        fs::create_dir_all(cwd.join("m1")).unwrap();
        fs::create_dir_all(cwd.join("m2")).unwrap();
        fs::write(cwd.join("m1/a.h"), []).unwrap();
        fs::write(cwd.join("m2/b.h"), []).unwrap();
        let m_dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\nEnd of search list.\n";
        let m_trace = concat!(
            "# 1 \"main.c\"\n",
            "#include \"m1/a.h\" /* clang -E -dI */\n",
            "# 1 \"m1/a.h\" 1\n",
            "#include \"../m2/b.h\" /* clang -E -dI */\n",
            "# 1 \"m1/../m2/b.h\" 1\n",
            "# 2 \"m1/a.h\" 2\n",
            "# 2 \"main.c\" 2\n",
        );
        let m_deps = vec!["main.c".into(), "m1/a.h".into(), "m2/b.h".into()];
        let mut m_st =
            trace(&cwd, Path::new("main.c"), &m_deps, m_trace.as_bytes(), m_dirs, None, None, &[], None, true).unwrap();
        let m_probe = IncludeProbe {
            is_next: false,
            is_quoted: true,
            name: "opt.h".into(),
            include_stack: vec![cwd.join("main.c"), cwd.join("m1/a.h"), cwd.join("m2/b.h")],
        };
        m_st.record_probe(&m_probe).unwrap();
        let m_search = m_st.finish().unwrap();
        assert!(m_search.absent.contains(&cwd.join("m1/opt.h")), "expected ancestor m1/opt.h pinned");
        assert!(m_search.unchanged());
        fs::write(cwd.join("m1/opt.h"), []).unwrap();
        assert!(!m_search.unchanged(), "creating ancestor m1/opt.h must invalidate MSVC probe");

        // P2-8: missing #line presumed filename returns Uncacheable (not Retryable).
        let l_trace = b"# 1 \"main.c\"\n# 1 \"grammar.y\"\n";
        let l_deps = vec!["main.c".into()];
        assert_eq!(
            trace(&cwd, Path::new("main.c"), &l_deps, l_trace, dirs, None, None, &[], None, false).err(),
            Some(TraceErr::Uncacheable)
        );

        fs::remove_dir_all(cwd).unwrap();
    }
}
