//! Unified compiler search-path adapter for Direct Mode (`layr-cc`).
//!
//! Uses the compiler's real search list (`-v`) and expanded include spellings (`-dI`) from the
//! same preprocessing invocation so system directories, `CPATH`/`C_INCLUDE_PATH`, quote-vs-angle
//! ordering, `#include_next` root indices, directory collisions, and Apple frameworks stay exact.
use super::probes::{IncludeProbe, hidden_probe_arg, suspicious_define_value};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TraceErr {
    Uncacheable,
    Retryable,
}

type Lookup<T> = Result<Option<T>, TraceErr>;

fn io_trace_err(err: &std::io::Error) -> TraceErr {
    if matches!(err.kind(), ErrorKind::NotADirectory | ErrorKind::InvalidInput) {
        TraceErr::Uncacheable
    } else {
        TraceErr::Retryable
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Search {
    absent: BTreeSet<PathBuf>,
    // `(dev, ino, is_dir)`. #import/#pragma once compare file identity, and directory
    // collision witnesses must fail if replaced by a regular file even with a reused inode.
    identities: BTreeMap<PathBuf, (u64, u64, bool)>,
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    let key = layr_objects::fsutil::FileStatKey::of(meta);
    (key.dev, key.ino)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Root {
    path: PathBuf,
    framework: bool,
    quote_only: bool,
}

/// Normalize `.` components lexically without resolving symlinks (e.g. `./gen/a.h` == `gen/a.h`).
pub(crate) fn normalize_lexical(path: &Path) -> PathBuf {
    path.components().filter(|c| *c != Component::CurDir).collect()
}

fn canon(path: &Path) -> Result<PathBuf, TraceErr> {
    fs::canonicalize(path).map_err(|e| io_trace_err(&e))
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
            Err(e) => Err(io_trace_err(&e)),
        }
    }

    fn pin_meta(&mut self, path: PathBuf, meta: &fs::Metadata, dir: bool) -> Result<(), TraceErr> {
        if let Some(&(_, _, was_dir)) = self.identities.get(&path) {
            return if was_dir == dir { Ok(()) } else { Err(TraceErr::Uncacheable) };
        }
        if if dir { !meta.is_dir() } else { !meta.is_file() } {
            return Err(TraceErr::Uncacheable); // For example an Xcode header map in the search list.
        }
        let (dev, ino) = identity(meta);
        self.identities.insert(path, (dev, ino, dir));
        Ok(())
    }

    fn pin(&mut self, path: &Path, dir: bool) -> Result<(), TraceErr> {
        let meta = self.stat(path)?.ok_or(TraceErr::Retryable)?;
        self.pin_meta(path.into(), &meta, dir)
    }

    fn roots(&mut self, cwd: &Path, stderr: &str) -> Option<Vec<Root>> {
        let mut lines = stderr.lines();
        loop {
            let line = lines.next()?;
            if line == "#include \"...\" search starts here:" {
                break;
            }
            if let Some(name) = line.strip_prefix("ignoring nonexistent directory \"") {
                self.absent.insert(cwd.join(name.strip_suffix('"')?));
            } else if let Some(name) = line.strip_prefix("ignoring duplicate directory \"") {
                self.pin(&cwd.join(name.strip_suffix('"')?), true).ok()?;
            } else if line.contains("duplicates a system directory") {
                // In this case Clang reports the retained system name twice
                // and omits the original, potentially symlinked user root.
                return None;
            }
        }
        let mut roots = Vec::new();
        let mut quote_only = true;
        for line in lines {
            match line {
                "#include <...> search starts here:" if quote_only => quote_only = false,
                "End of search list." if !quote_only => return Some(roots),
                _ => {
                    let name = line.strip_prefix(' ')?;
                    let framework = name.strip_suffix(" (framework directory)");
                    if framework.is_some() && cwd.join(name).try_exists().ok()? {
                        return None; // A literal suffix in an ordinary -I path is ambiguous.
                    }
                    let path = cwd.join(framework.unwrap_or(name));
                    self.pin(&path, true).ok()?;
                    roots.push(Root { path, framework: framework.is_some(), quote_only });
                }
            }
        }
        None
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
                    return Err(TraceErr::Uncacheable); // ENOTDIR (e.g. `<version/opt.h>`).
                }
            } else if meta.is_file() {
                return Ok(Some(()));
            } else {
                // Pin directory collisions (e.g. `<ios>` vs `src/ios/`).
                self.pin_meta(path, &meta, true)?;
                return Ok(None);
            }
        }
        Err(TraceErr::Uncacheable)
    }

    fn resolve_from(
        &mut self,
        roots: &[Root],
        start_idx: usize,
        origin: Option<&Path>,
        is_quoted: bool,
        name: &Path,
    ) -> Lookup<(PathBuf, Option<usize>)> {
        if matches!(name.components().next(), Some(Component::RootDir | Component::Prefix(_))) {
            return Err(TraceErr::Uncacheable);
        }
        let is_plain = name.components().all(|p| matches!(p, Component::Normal(_)));
        if let Some(dir) = origin
            && self.has_header(dir, name)?.is_some()
        {
            return Ok(Some((dir.join(name), None)));
        }
        let mut parts = name.components();
        let first = is_plain.then(|| parts.next().and_then(|c| c.as_os_str().to_str())).flatten();
        let tail = parts.as_path();
        let mut bound = false;
        for (idx, root) in roots.iter().enumerate().skip(start_idx) {
            if root.quote_only && !is_quoted {
                continue;
            }
            if !root.framework {
                if self.has_header(&root.path, name)?.is_some() {
                    return Ok(Some((root.path.join(name), Some(idx))));
                }
            } else if let Some(first) = first
                && !bound
                && !tail.as_os_str().is_empty()
            {
                let bundle = root.path.join(format!("{first}.framework"));
                if self.probe_dir(&bundle)?.is_none() {
                    continue;
                }
                bound = true;
                if self.stat(&bundle.join(".system_framework"))?.is_some() {
                    return Err(TraceErr::Uncacheable);
                }
                for sub in ["Headers", "PrivateHeaders"] {
                    let dir = bundle.join(sub);
                    if self.probe_dir(&dir)?.is_some() && self.has_header(&dir, tail)?.is_some() {
                        return Ok(Some((dir.join(tail), Some(idx))));
                    }
                }
            }
        }
        Ok(None)
    }
}

/// Transient compiler search state carried from `Lookup` to `Store` so literal `__has_include`
/// probes discovered while hashing dependencies can be resolved before finalizing `Search`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TraceState {
    search: Search,
    roots: Vec<Root>,
    seen: BTreeSet<PathBuf>,
    #[serde(default)]
    probed: BTreeSet<PathBuf>,
    dependencies: BTreeSet<PathBuf>,
    #[serde(default)]
    header_roots: BTreeMap<PathBuf, i32>,
}

impl TraceState {
    pub(crate) fn dependencies(&self) -> &BTreeSet<PathBuf> {
        &self.dependencies
    }

    /// Resolve one literal `__has_include` / `__has_include_next` probe from `file`, recording
    /// absent-path probes and any matched file in `probed` and `search`.
    pub(crate) fn record_probe(&mut self, file: &Path, probe: &IncludeProbe) -> Result<(), TraceErr> {
        let name = Path::new(&probe.name);
        if name.components().any(|p| !matches!(p, Component::Normal(_))) {
            return Err(TraceErr::Uncacheable);
        }
        let (start_idx, origin) = if probe.is_next {
            match self.header_roots.get(&canon(file)?).copied() {
                Some(i) if i >= 0 => (i as usize + 1, None),
                Some(-1) => (0, probe.is_quoted.then(|| file.parent()).flatten()),
                _ => return Err(TraceErr::Uncacheable),
            }
        } else {
            (0, if probe.is_quoted { Some(file.parent().ok_or(TraceErr::Uncacheable)?) } else { None })
        };
        if let Some((path, _)) = self.search.resolve_from(&self.roots, start_idx, origin, probe.is_quoted, name)? {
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
            return Err(TraceErr::Uncacheable);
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
) -> Option<TraceState> {
    let mut search = Search::default();
    // An absent SDKROOT can be ignored without any diagnostic from the driver.
    if let Some(root) = sdk.map(Path::new).filter(|p| p.is_absolute()) {
        search.probe_dir(root).ok()?;
    }
    let stderr_str = std::str::from_utf8(stderr).ok()?;
    let is_clang = stderr_str.contains("clang -cc1") || stderr_str.contains("clang version ");
    let roots = search.roots(cwd, stderr_str)?;
    let dependencies: BTreeSet<PathBuf> = deps.iter().map(|p| normalize_lexical(&cwd.join(p))).collect();
    let deps_canon: BTreeSet<PathBuf> = dependencies.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
    let (mut seen, mut header_roots) = (BTreeSet::new(), BTreeMap::new());
    // Clang emits SDKSettings.json and content-flagged config files in `-MD` without `-dI` lines.
    // The SDK root may come from an explicit `-isysroot` flag or the driver's implicit `-cc1 -isysroot`.
    let mut toks = stderr_str.split_whitespace();
    let implicit_sysroot = toks.find(|&t| t == "-isysroot").and_then(|_| toks.next()).map(|s| cwd.join(s.trim_matches('"')));
    for p in [isysroot.map(Path::to_path_buf), implicit_sysroot]
        .into_iter()
        .flatten()
        .map(|s| s.join("SDKSettings.json"))
        .chain(content_paths.iter().cloned())
        .map(|p| normalize_lexical(&p))
    {
        if fs::canonicalize(&p).is_ok_and(|c| deps_canon.contains(&c)) {
            search.pin(&p, false).ok()?;
            seen.insert(p);
        }
    }
    let mut record_seen = |resolved: PathBuf, idx: Option<usize>| -> Option<PathBuf> {
        let norm = normalize_lexical(&resolved);
        let code = idx.map_or(-1, |i| i as i32);
        header_roots
            .entry(fs::canonicalize(&norm).ok()?)
            .and_modify(|p| {
                if *p != code {
                    *p = -2;
                }
            })
            .or_insert(code);
        seen.insert(norm.clone());
        Some(norm)
    };
    let main_input = record_seen(cwd.join(input), None)?;

    let is_virt = |s: &str| matches!(s, "<built-in>" | "<command line>" | "<command-line>");
    let same = |a: &Path, b: &Path| a == b || fs::canonicalize(a).ok() == fs::canonicalize(b).ok();
    let mut stack = vec![(main_input, None)];
    let mut pending_root: Option<(PathBuf, Option<usize>)> = None;
    for line in std::str::from_utf8(stdout).ok()?.lines() {
        let Some(directive) = line.strip_prefix('#') else { continue };
        if let Some(marker) = directive.strip_prefix(' ')
            && marker.starts_with(|c: char| c.is_ascii_digit())
        {
            let (_, rest) = marker.split_once('"')?;
            let (file, flags) = rest.split_once('"')?;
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
                            search.resolve_from(&roots, 0, None, false, Path::new("stdc-predef.h")).ok().flatten()?;
                        if !same(&resolved, &fpath) {
                            return None;
                        }
                        record_seen(resolved, idx)?;
                        idx
                    } else if !virt {
                        pending_root.take().filter(|p| same(&p.0, &fpath)).and_then(|p| p.1)
                    } else {
                        None
                    };
                    stack.push((fpath.clone(), r_idx));
                }
                Some("2") => {
                    stack.pop()?;
                }
                _ => {}
            }
            if !is_clang && virt && stack.len() == 1 {
                continue;
            }
            let top = &stack.last()?.0;
            if if virt { top != &fpath } else { !same(top, &fpath) } {
                return None;
            }
        } else if let Some(inc) = directive.strip_suffix(" /* clang -E -dI */").or_else(|| (!is_clang).then_some(directive)) {
            let (is_next, spelling) = if let Some(s) = inc.strip_prefix("include_next ") {
                (true, s)
            } else if let Some(s) = inc.strip_prefix("include ").or_else(|| inc.strip_prefix("import ")) {
                (false, s)
            } else if inc.starts_with("include") || inc.starts_with("import") {
                return None;
            } else {
                continue;
            };
            let (is_quoted, raw_name) = if let Some(n) = spelling.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                (false, n)
            } else {
                (true, spelling.strip_prefix('"').and_then(|s| s.strip_suffix('"'))?)
            };
            let (parent_path, parent_idx) = stack.last()?;
            let (start_idx, origin) = if parent_path.to_str().is_some_and(is_virt) {
                (0, is_quoted.then_some(cwd))
            } else if is_next && let Some(i) = *parent_idx {
                (i + 1, None)
            } else {
                if !is_next && is_quoted && !fs::canonicalize(parent_path).is_ok_and(|c| deps_canon.contains(&c)) {
                    return None;
                }
                (0, is_quoted.then(|| parent_path.parent()).flatten())
            };
            let (resolved, root_idx) =
                search.resolve_from(&roots, start_idx, origin, is_quoted, Path::new(raw_name)).ok().flatten()?;
            let eff_root = root_idx.or(*parent_idx);
            let norm = record_seen(resolved, eff_root)?;
            pending_root = Some((norm, eff_root));
        } else if directive.starts_with("include") || directive.starts_with("import") {
            return None;
        }
    }
    if stack.len() != 1 {
        return None;
    }
    Some(TraceState { search, roots, seen, probed: BTreeSet::new(), dependencies, header_roots })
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
            trace(&cwd, input, &deps, txt, d, sdk, None, &[]).and_then(|s| s.finish().ok())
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
}
