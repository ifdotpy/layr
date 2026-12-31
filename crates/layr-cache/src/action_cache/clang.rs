//! Unified compiler search-path adapter for Direct Mode (`layr-cc`).
//!
//! Uses the compiler's real search list (`-v`) and expanded include spellings (`-dI`) from the
//! same preprocessing invocation so system directories, `CPATH`/`C_INCLUDE_PATH`, quote-vs-angle
//! ordering, `#include_next` root indices, directory collisions, and Apple frameworks stay exact.
use super::probes::{IncludeProbe, hidden_probe_arg, suspicious_define_value};
use layr_objects::fsutil::FileStatKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::str::from_utf8;

pub(crate) fn supported(args: &[String]) -> bool {
    let mut prev_d = false;
    cfg!(unix)
        && args.iter().all(|a| {
            let bad_d = if std::mem::replace(&mut prev_d, a == "-D") { Some(a.as_str()) } else { a.strip_prefix("-D") };
            !bad_d.is_some_and(suspicious_define_value)
                && !matches!(a.as_str(), "-I-" | "-imacros")
                && !a.starts_with("-iframeworkwithsysroot")
                && !a.starts_with("-isystem-after")
                && !hidden_probe_arg(a)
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

fn io_trace_err(err: std::io::Error) -> TraceErr {
    if matches!(err.kind(), ErrorKind::NotADirectory | ErrorKind::InvalidInput) { Uncacheable } else { Retryable }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Search {
    absent: BTreeSet<PathBuf>,
    // `(dev, ino, is_dir)`. #import/#pragma once compare file identity, and directory
    // collision witnesses must fail if replaced by a regular file even with a reused inode.
    identities: BTreeMap<PathBuf, (u64, u64, bool)>,
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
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
    fs::canonicalize(path).map_err(io_trace_err)
}

impl Search {
    #[cfg(test)]
    pub(crate) fn absent_paths(&self) -> &BTreeSet<PathBuf> {
        &self.absent
    }

    pub(crate) fn unchanged(&self) -> bool {
        self.absent.iter().all(|p| matches!(p.try_exists(), Ok(false)))
            && self.identities.iter().all(|(path, &(dev, ino, is_dir))| {
                fs::metadata(path).is_ok_and(|m| identity(&m) == (dev, ino) && if is_dir { m.is_dir() } else { m.is_file() })
            })
    }

    fn stat(&mut self, path: &Path) -> Lookup<fs::Metadata> {
        if self.absent.contains(path) {
            return Ok(None);
        }
        match fs::metadata(path) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.absent.insert(path.into());
                Ok(None)
            }
            Err(e) => Err(io_trace_err(e)),
        }
    }

    fn pin_meta(&mut self, path: PathBuf, meta: &fs::Metadata, dir: bool) -> Result<(), TraceErr> {
        if let Some(&(_, _, was_dir)) = self.identities.get(&path) {
            return if was_dir == dir { Ok(()) } else { Err(Uncacheable) };
        }
        if if dir { !meta.is_dir() } else { !meta.is_file() } {
            return Err(Uncacheable); // For example an Xcode header map in the search list.
        }
        let (dev, ino) = identity(meta);
        self.identities.insert(path, (dev, ino, dir));
        Ok(())
    }

    fn pin(&mut self, path: &Path, dir: bool) -> Result<(), TraceErr> {
        let meta = self.stat(path)?.ok_or(Retryable)?;
        self.pin_meta(path.into(), &meta, dir)
    }

    fn roots(&mut self, cwd: &Path, stderr: &str) -> Result<Vec<Root>, TraceErr> {
        let mut lines = stderr.lines();
        loop {
            let line = unc(lines.next())?;
            if line == "#include \"...\" search starts here:" {
                break;
            }
            if let Some(name) = line.strip_prefix("ignoring nonexistent directory \"") {
                self.absent.insert(cwd.join(unc(name.strip_suffix('"'))?));
            } else if let Some(name) = line.strip_prefix("ignoring duplicate directory \"").and_then(|r| r.strip_suffix('"')) {
                self.pin(&cwd.join(name), true)?;
            } else if line.contains("duplicates a system directory") {
                // In this case Clang reports the retained system name twice
                // and omits the original, potentially symlinked user root.
                return Err(Uncacheable);
            }
        }
        let mut roots = Vec::new();
        let mut quote_only = true;
        for line in lines {
            match line {
                "#include <...> search starts here:" if quote_only => quote_only = false,
                "End of search list." if !quote_only => return Ok(roots),
                _ => {
                    let name = unc(line.strip_prefix(' '))?;
                    let framework = name.strip_suffix(" (framework directory)");
                    if framework.is_some() && cwd.join(name).try_exists().map_err(io_trace_err)? {
                        return Err(Uncacheable); // A literal suffix in an ordinary -I path is ambiguous.
                    }
                    let path = cwd.join(framework.unwrap_or(name));
                    self.pin(&path, true)?;
                    roots.push(Root { path, framework: framework.is_some(), quote_only });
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
            path.push(part);
            let Some(meta) = self.stat(&path)? else { return Ok(None) };
            if parts.peek().is_some() {
                if !meta.is_dir() {
                    return Err(Uncacheable); // ENOTDIR (e.g. `<version/opt.h>`).
                }
            } else if meta.is_file() {
                return Ok(Some(()));
            } else {
                // Pin directory collisions (e.g. `<ios>` vs `src/ios/`).
                self.pin_meta(path, &meta, true)?;
                return Ok(None);
            }
        }
        Err(Uncacheable)
    }

    fn probe_framework(&mut self, root: &Path, first: &str, tail: &Path) -> Lookup<Option<PathBuf>> {
        let bundle = root.join(format!("{first}.framework"));
        if self.probe_dir(&bundle)?.is_none() {
            return Ok(None);
        }
        if self.stat(&bundle.join(".system_framework"))?.is_some() {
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

    fn resolve_from(
        &mut self,
        roots: &[Root],
        start_idx: usize,
        origin: Option<&Path>,
        includer: Option<&Path>,
        is_quoted: bool,
        name: &Path,
    ) -> Lookup<(PathBuf, Option<i32>)> {
        if matches!(name.components().next(), Some(Component::RootDir | Component::Prefix(_))) {
            return Err(Uncacheable);
        }
        let is_plain = is_plain_rel(name);
        if let Some(dir) = origin
            && self.has_header(dir, name)?.is_some()
        {
            return Ok(Some((dir.join(name), None)));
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
                && let Some(hit) = self.probe_framework(&root.path, first, tail)?
            {
                bound = true;
                if let Some(p) = hit {
                    return Ok(Some((p, Some(idx as i32))));
                }
            }
        }
        if let (Some(inc), Some(first)) = (includer, fw_target) {
            for anc in inc.ancestors().skip(1).filter(|a| a.extension() == Some(OsStr::new("framework"))) {
                if self.stat(&anc.join(".system_framework"))?.is_some() {
                    return Err(Uncacheable);
                }
                let fw_dir = anc.join("Frameworks");
                if self.probe_dir(&fw_dir)?.is_some()
                    && let Some(Some(p)) = self.probe_framework(&fw_dir, first, tail)?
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
    seen: BTreeSet<PathBuf>,
    probed: BTreeSet<PathBuf>,
    dependencies: BTreeSet<PathBuf>,
    header_roots: BTreeMap<PathBuf, i32>,
}

impl TraceState {
    /// Resolve one literal `__has_include` / `__has_include_next` probe from `file`, recording
    /// absent-path probes and any matched file in `probed` and `search`.
    pub(crate) fn record_probe(&mut self, file: &Path, probe: &IncludeProbe) -> Result<(), TraceErr> {
        let name = Path::new(&probe.name);
        if !is_plain_rel(name) {
            return Err(Uncacheable);
        }
        let (start_idx, origin) = if probe.is_next {
            match self.header_roots.get(&canon(file)?).copied() {
                Some(i) if i >= 0 => (i as usize + 1, None),
                Some(-1) => (0, probe.is_quoted.then(|| file.parent()).flatten()),
                _ => return Err(Uncacheable),
            }
        } else {
            (0, if probe.is_quoted { Some(unc(file.parent())?) } else { None })
        };
        if let Some((path, _)) = self.search.resolve_from(&self.roots, start_idx, origin, Some(file), probe.is_quoted, name)? {
            self.search.pin(&path, false)?;
            self.probed.insert(normalize_lexical(&path));
        }
        Ok(())
    }

    /// Verify every `-dI` include is in `-MD` and every `-MD` dependency is accounted for by
    /// `-dI`, forced `-include`, metadata deps, or a literal `__has_include` probe, then pin all.
    pub(crate) fn finish(mut self) -> Result<Search, TraceErr> {
        let canon_set = |paths: &BTreeSet<PathBuf>| paths.iter().map(|p| canon(p)).collect::<Result<BTreeSet<_>, _>>();
        let seen_canon = canon_set(&self.seen)?;
        let deps_canon = canon_set(&self.dependencies)?;
        let probed_canon = canon_set(&self.probed)?;
        if !seen_canon.is_subset(&deps_canon) || !deps_canon.iter().all(|d| seen_canon.contains(d) || probed_canon.contains(d)) {
            return Err(Uncacheable);
        }
        for path in &self.dependencies {
            self.search.pin(path, false)?;
        }
        Ok(self.search)
    }
}

pub(crate) fn trace(
    cwd: &Path,
    input: &Path,
    deps: &[String],
    stdout: &[u8],
    stderr: &[u8],
    sdk: Option<&str>,
    isysroot: Option<&Path>,
    content_paths: &[PathBuf],
) -> Result<TraceState, TraceErr> {
    let mut search = Search::default();
    // An absent SDKROOT can be ignored without any diagnostic from the driver.
    if let Some(root) = sdk.map(Path::new).filter(|p| p.is_absolute()) {
        search.probe_dir(root)?;
    }
    let stderr_str = from_utf8(stderr).map_err(|_| Uncacheable)?;
    let is_clang = stderr_str.contains("clang -cc1") || stderr_str.contains("clang version ");
    let roots = search.roots(cwd, stderr_str)?;
    let dependencies: BTreeSet<_> = deps.iter().map(|p| normalize_lexical(&cwd.join(p))).collect();
    let deps_canon: BTreeSet<_> = dependencies.iter().map(|p| canon(p)).collect::<Result<_, _>>()?;
    let (mut seen, mut header_roots) = (BTreeSet::new(), BTreeMap::new());
    // Clang emits SDKSettings.json and content-flagged config files in `-MD` without `-dI` lines.
    // The SDK root may come from an explicit `-isysroot` flag or the driver's implicit `-cc1 -isysroot`.
    let mut toks = stderr_str.split_whitespace();
    let implicit_sysroot = toks.find(|&t| t == "-isysroot").and_then(|_| toks.next()).map(|s| cwd.join(s.trim_matches('"')));
    for p in isysroot
        .map(PathBuf::from)
        .into_iter()
        .chain(implicit_sysroot)
        .map(|s| s.join("SDKSettings.json"))
        .chain(content_paths.iter().cloned())
        .map(|p| normalize_lexical(&p))
    {
        match fs::canonicalize(&p) {
            Ok(c) if deps_canon.contains(&c) => {
                search.pin(&p, false)?;
                seen.insert(p);
            }
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_trace_err(e)),
            _ => {}
        }
    }
    let mut record_seen = |resolved: PathBuf, idx: Option<i32>| -> Result<PathBuf, TraceErr> {
        let norm = normalize_lexical(&resolved);
        let code = idx.unwrap_or(-1);
        header_roots
            .entry(canon(&norm)?)
            .and_modify(|p| {
                if *p != code {
                    *p = -2;
                }
            })
            .or_insert(code);
        seen.insert(norm.clone());
        Ok(norm)
    };
    let main_input = record_seen(cwd.join(input), None)?;

    let is_virt = |s: &str| matches!(s, "<built-in>" | "<command line>" | "<command-line>");
    let same = |a: &Path, b: &Path| -> Result<bool, TraceErr> { Ok(a == b || canon(a)? == canon(b)?) };
    let mut stack = vec![(main_input, None)];
    let mut pending_root: Option<(PathBuf, Option<i32>)> = None;
    for line in from_utf8(stdout).map_err(|_| Uncacheable)?.lines() {
        let Some(directive) = line.strip_prefix('#') else { continue };
        if let Some(marker) = directive.strip_prefix(' ')
            && marker.starts_with(|c: char| c.is_ascii_digit())
        {
            let (_, rest) = unc(marker.split_once('"'))?;
            let (file, flags) = unc(rest.split_once('"'))?;
            let virt = is_virt(file);
            let fpath = if virt { PathBuf::from(file) } else { normalize_lexical(&cwd.join(file)) };
            match flags.split_whitespace().next() {
                Some("1") => {
                    let r_idx = if !is_clang
                        && pending_root.is_none()
                        && stack.len() == 1
                        && fpath.file_name() == Some(OsStr::new("stdc-predef.h"))
                    {
                        let (resolved, idx) =
                            unc(search.resolve_from(&roots, 0, None, None, false, Path::new("stdc-predef.h"))?)?;
                        if !same(&resolved, &fpath)? {
                            return Err(Uncacheable);
                        }
                        record_seen(resolved, idx)?;
                        idx
                    } else if !virt {
                        match pending_root.take() {
                            Some(p) if same(&p.0, &fpath)? => p.1,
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
            if if virt { top != &fpath } else { !same(top, &fpath)? } {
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
            let (parent_path, parent_idx) = unc(stack.last())?;
            let parent_virt = parent_path.to_str().is_some_and(is_virt);
            let (start_idx, origin) = if parent_virt {
                (0, is_quoted.then_some(cwd))
            } else if is_next && let Some(i) = *parent_idx {
                if i < 0 {
                    return Err(Uncacheable);
                }
                (i as usize + 1, None)
            } else {
                if !is_next && is_quoted && !deps_canon.contains(&canon(parent_path)?) {
                    return Err(Uncacheable);
                }
                (0, is_quoted.then(|| parent_path.parent()).flatten())
            };
            let includer = (!parent_virt).then_some(parent_path.as_path());
            let (resolved, root_idx) =
                unc(search.resolve_from(&roots, start_idx, origin, includer, is_quoted, Path::new(raw_name))?)?;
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
    Ok(TraceState { search, roots, seen, probed: BTreeSet::new(), dependencies, header_roots })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unobservable_arg_queries_are_rejected() {
        for arg in ["-D__has_embed=1", "-DFOO=a##b", "-DLINE=#line 18", "-D__has_include=0", "-DX=??="] {
            assert!(hidden_probe_arg(arg), "expected rejection for {arg}");
        }
        assert!(!hidden_probe_arg("-include"));
        assert!(!hidden_probe_arg("gen/abi_stamp.h"));
        assert!(!supported(&["-D".into(), "CHECK=CAT(__has_,include)".into()]));
        assert!(!supported(&["-DCHECK=__has_".into()]));
        assert!(supported(&["-D__DATE__=".into(), "-D_LIBCPP_CONSTINIT=constinit".into()]));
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
            trace(&cwd, input, &deps, txt, d, sdk, None, &[]).ok().and_then(|s| s.finish().ok())
        };
        let search = run(trace_text.as_bytes(), dirs, None).unwrap();
        assert_eq!(
            search.absent,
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
        let search = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[])
            .ok()
            .and_then(|s| s.finish().ok())
            .expect("include_next + forced -include should trace cleanly");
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
        let active_probe = IncludeProbe { is_next: false, is_quoted: false, name: "active.h".into() };
        let inactive_probe = IncludeProbe { is_next: false, is_quoted: false, name: "inactive.h".into() };

        let deps = vec!["input.cc".to_string(), "inc/active.h".to_string()];
        let mut st = trace(&cwd, Path::new("input.cc"), &deps, trace_text, dirs, None, None, &[]).unwrap();
        st.record_probe(&input, &active_probe).unwrap();
        st.record_probe(&input, &inactive_probe).unwrap();
        let search = st.finish().expect("active and inactive probes should finish cleanly");
        assert!(search.unchanged());
        fs::remove_file(&inactive).unwrap();
        assert!(!search.unchanged(), "deleting pinned inactive-branch probe must invalidate trace");
        fs::write(&inactive, []).unwrap();

        let deps_extra = vec!["input.cc".to_string(), "inc/active.h".to_string(), "inc/extra.h".to_string()];
        let mut st_extra = trace(&cwd, Path::new("input.cc"), &deps_extra, trace_text, dirs, None, None, &[]).unwrap();
        st_extra.record_probe(&input, &active_probe).unwrap();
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
        let mut search = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[])
            .ok()
            .and_then(|s| s.finish().ok())
            .expect("directory matching header name in r1 should continue to r2/ios");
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
        let search = trace(&cwd, Path::new("sub/input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[])
            .ok()
            .and_then(|s| s.finish().ok())
            .expect("relative ../ include should resolve across non-framework roots");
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
        let mut st = trace(&cwd, Path::new("main.c"), &deps, gcc_stdout.as_bytes(), dirs, None, None, &[])
            .expect("GCC -E -v -dI trace with stdc-predef.h should succeed");
        // ENOTDIR `<ver/opt.h>` fails closed as Uncacheable (never collapsed to Absent).
        let enotdir = IncludeProbe { is_next: false, is_quoted: false, name: "ver/opt.h".into() };
        assert_eq!(st.record_probe(&cwd.join("main.c"), &enotdir), Err(TraceErr::Uncacheable));
        // Header included through two different roots marks root Ambiguous for __has_include_next.
        let ambig = IncludeProbe { is_next: true, is_quoted: false, name: "opt.h".into() };
        assert_eq!(st.record_probe(&cwd.join("inc/sub/h.h"), &ambig), Err(TraceErr::Uncacheable));
        assert!(st.finish().is_ok());
        fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn subframework_probes_and_nested_system_framework_and_retryable_io() {
        assert!(!supported(&["-DT=__TIME__".into()]));
        assert!(!supported(&["-D".into(), "T=__TIME__".into()]));
        assert!(supported(&["-D__TIME__=".into()]));

        let cwd = std::env::temp_dir().join(format!("layr-cc-subfw-{}", rand::random::<u64>()));
        fs::create_dir_all(cwd.join("fw/Foo.framework/Headers")).unwrap();
        fs::write(cwd.join("main.c"), []).unwrap();
        let foo_h = cwd.join("fw/Foo.framework/Headers/Foo.h");
        fs::write(&foo_h, []).unwrap();
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n fw (framework directory)\nEnd of search list.\n";
        let trace_text = concat!(
            "# 1 \"main.c\"\n",
            "#include <Foo/Foo.h> /* clang -E -dI */\n",
            "# 1 \"fw/Foo.framework/Headers/Foo.h\" 1\n",
            "# 2 \"main.c\" 2\n",
        );
        let deps = vec!["main.c".to_string(), "fw/Foo.framework/Headers/Foo.h".to_string()];
        let probe = IncludeProbe { is_next: false, is_quoted: false, name: "Bar/opt.h".into() };

        // Absent Foo.framework/Frameworks invalidates once subframework header is created.
        let mut st = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[]).unwrap();
        st.record_probe(&foo_h, &probe).unwrap();
        let search = st.finish().unwrap();
        assert!(search.unchanged());
        fs::create_dir_all(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Headers")).unwrap();
        assert!(!search.unchanged(), "creating Foo.framework/Frameworks must invalidate absent probe");

        // Existing Frameworks dir without Bar.framework invalidates when Bar.framework is created.
        fs::write(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/Headers/opt.h"), []).unwrap();
        let mut st2 = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[]).unwrap();
        st2.record_probe(&foo_h, &probe).unwrap();
        let s2 = st2.finish().unwrap();
        assert!(s2.unchanged());

        // .system_framework inside enclosing or subframework fails closed as Uncacheable.
        fs::write(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/.system_framework"), []).unwrap();
        let mut st3 = trace(&cwd, Path::new("main.c"), &deps, trace_text.as_bytes(), dirs, None, None, &[]).unwrap();
        assert_eq!(st3.record_probe(&foo_h, &probe), Err(TraceErr::Uncacheable));

        // Nested A.framework/Frameworks/B.framework/Headers/B.h sees sibling C.framework.
        fs::remove_file(cwd.join("fw/Foo.framework/Frameworks/Bar.framework/.system_framework")).unwrap();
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
        let n_st = trace(&cwd, Path::new("main.c"), &n_deps, n_trace.as_bytes(), dirs, None, None, &[]).unwrap();
        assert!(n_st.finish().unwrap().unchanged());

        // P2-12: transient IO error inside trace returns Retryable, not Uncacheable.
        let missing_deps = vec!["main.c".to_string(), "does/not/exist.h".to_string()];
        assert_eq!(
            trace(&cwd, Path::new("main.c"), &missing_deps, b"# 1 \"main.c\"\n", dirs, None, None, &[]).err(),
            Some(TraceErr::Retryable)
        );

        fs::remove_dir_all(cwd).unwrap();
    }
}
