//! Clang's framework search adapter. Use the driver's search list (-v) and the
//! expanded include spellings (-dI) from the same preprocessing invocation.
//! A depfile alone doesn't say which *missing* bundles could change the result.
use super::probes::{IncludeProbe, hidden_probe_arg};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub(crate) fn frameworks(args: &[String]) -> bool {
    if args.iter().any(|a| a.starts_with("-F") || a.starts_with("-iframework")) {
        return true;
    }
    // Darwin SDKs add framework directories even without an explicit -F.
    let darwin = cfg!(target_os = "macos") || args.iter().any(|a| a.contains("-apple-"));
    darwin && args.iter().any(|a| a == "-isysroot" || a.starts_with("--sysroot"))
}

pub(crate) fn supported(args: &[String]) -> bool {
    cfg!(unix)
        && !args.iter().any(|a| {
            matches!(a.as_str(), "-I-" | "-imacros")
                || a.starts_with("-iframeworkwithsysroot")
                || a.starts_with("-isystem-after")
                || hidden_probe_arg(a)
        })
}

pub(crate) const TRACE_FLAGS: [&str; 2] = ["-v", "-dI"];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Search {
    absent: BTreeSet<PathBuf>,
    // #import and #pragma once compare file identity. Replacing two identical
    // files by hard links can change the object without changing either hash.
    identities: BTreeMap<PathBuf, (u64, u64)>,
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
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

impl Search {
    pub(crate) fn unchanged(&self) -> bool {
        self.absent.iter().all(|p| matches!(p.try_exists(), Ok(false)))
            && self.identities.iter().all(|(path, expected)| fs::metadata(path).is_ok_and(|m| identity(&m) == *expected))
    }

    fn pin(&mut self, path: &Path, directory: bool) -> Option<()> {
        if !self.identities.contains_key(path) {
            let meta = fs::metadata(path).ok()?;
            if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
                return None; // For example an Xcode header map in the search list.
            }
            self.identities.insert(path.into(), identity(&meta));
        }
        Some(())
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
                self.pin(&cwd.join(name.strip_suffix('"')?), true)?;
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
                    self.pin(&path, true)?;
                    roots.push(Root { path, framework: framework.is_some(), quote_only });
                }
            }
        }
        None
    }

    // Collapse missing Foo/Bar.h and Foo/Baz.h to a single probe for Foo.
    fn exists(&mut self, path: &Path) -> Option<bool> {
        if self.absent.contains(path) {
            return Some(false);
        }
        if path.try_exists().ok()? {
            return Some(true);
        }
        self.absent.insert(path.into());
        Some(false)
    }

    fn has_header(&mut self, dir: &Path, relative: &Path) -> Option<bool> {
        let mut path = dir.to_owned();
        for part in relative {
            path.push(part);
            if !self.exists(&path)? {
                return Some(false);
            }
        }
        if path.is_file() {
            Some(true)
        } else if path.is_dir() {
            // An earlier `-I` directory matching the header name (e.g. `<ios>` vs `src/ios/`)
            // must be pinned so replacing it with a header file invalidates the trace.
            self.pin(&path, true)?;
            Some(false)
        } else {
            None
        }
    }

    fn resolve_from(
        &mut self,
        roots: &[Root],
        start_idx: usize,
        origin: Option<&Path>,
        name: &Path,
    ) -> Option<(PathBuf, Option<usize>)> {
        if name.components().any(|p| matches!(p, Component::RootDir | Component::Prefix(_))) {
            return None;
        }
        let is_plain = name.components().all(|p| matches!(p, Component::Normal(_)));
        if let Some(dir) = origin
            && self.has_header(dir, name)?
        {
            return Some((dir.join(name), None));
        }
        let mut parts = name.components();
        let first = is_plain.then(|| parts.next().and_then(|c| c.as_os_str().to_str())).flatten();
        let tail = parts.as_path();
        let mut bound = false;
        for (idx, root) in roots.iter().enumerate().skip(start_idx) {
            if root.quote_only && origin.is_none() {
                continue;
            }
            if !root.framework {
                if self.has_header(&root.path, name)? {
                    return Some((root.path.join(name), Some(idx)));
                }
            } else if let Some(first) = first
                && !bound
                && !tail.as_os_str().is_empty()
            {
                let bundle = root.path.join(format!("{first}.framework"));
                if !self.exists(&bundle)? {
                    continue;
                }
                // Clang binds the first bundle even when neither header exists.
                bound = true;
                self.pin(&bundle, true)?;
                if self.exists(&bundle.join(".system_framework"))? {
                    return None;
                }
                for sub in ["Headers", "PrivateHeaders"] {
                    let dir = bundle.join(sub);
                    if self.exists(&dir)? {
                        self.pin(&dir, true)?;
                        if self.has_header(&dir, tail)? {
                            return Some((dir.join(tail), Some(idx)));
                        }
                    }
                }
            }
        }
        None
    }
}

fn find_enclosing_root(roots: &[Root], path: &Path) -> Option<usize> {
    let canon = fs::canonicalize(path).ok()?;
    let mut best: Option<(usize, usize)> = None;
    for (idx, root) in roots.iter().enumerate() {
        let Ok(rc) = fs::canonicalize(&root.path) else { continue };
        if canon.starts_with(&rc) {
            let depth = rc.components().count();
            if best.is_none_or(|(_, d)| depth > d) {
                best = Some((idx, depth));
            }
        }
    }
    best.map(|(idx, _)| idx)
}

/// Transient framework search state carried from `Lookup` to `Store` so literal `__has_include`
/// probes discovered while hashing dependencies can be resolved before finalizing `Search`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TraceState {
    search: Search,
    roots: Vec<Root>,
    cwd: PathBuf,
    seen: BTreeSet<PathBuf>,
    #[serde(default)]
    probed: BTreeSet<PathBuf>,
    dependencies: BTreeSet<PathBuf>,
}

impl TraceState {
    /// Resolve one literal `__has_include` / `__has_include_next` probe from `file`, recording
    /// absent-path probes and any matched file in `probed` and `search`.
    pub(crate) fn record_probe(&mut self, file: &Path, probe: &IncludeProbe) -> Option<()> {
        let name = Path::new(&probe.name);
        if name.components().any(|p| !matches!(p, Component::Normal(_))) {
            return None;
        }
        let resolved = if probe.is_next {
            let parent_idx = find_enclosing_root(&self.roots, file)?;
            self.search.resolve_from(&self.roots, parent_idx + 1, None, name)
        } else {
            let origin = probe.is_quoted.then(|| file.parent()).flatten();
            self.search.resolve_from(&self.roots, 0, origin, name)
        };
        if let Some((path, _)) = resolved {
            self.search.pin(&path, false)?;
            self.probed.insert(normalize_lexical(&path));
        }
        Some(())
    }

    /// Verify every `-dI` include is in `-MD` and every `-MD` dependency is accounted for by
    /// `-dI`, forced `-include`, metadata deps, or a literal `__has_include` probe, then pin all.
    pub(crate) fn finish(mut self) -> Option<Search> {
        let seen_canon: BTreeSet<PathBuf> = self.seen.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
        let deps_canon: BTreeSet<PathBuf> = self.dependencies.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
        let probed_canon: BTreeSet<PathBuf> = self.probed.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
        if !seen_canon.is_subset(&deps_canon) {
            return None;
        }
        if !deps_canon.iter().all(|d| seen_canon.contains(d) || probed_canon.contains(d)) {
            return None;
        }
        for path in &self.dependencies {
            self.search.pin(path, false)?;
        }
        Some(self.search)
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
    if let Some(root) = sdk.map(Path::new).filter(|p| p.is_absolute())
        && search.exists(root)?
    {
        search.pin(root, true)?;
    }
    let roots = search.roots(cwd, std::str::from_utf8(stderr).ok()?)?;
    let dependencies: BTreeSet<PathBuf> = deps.iter().map(|p| normalize_lexical(&cwd.join(p))).collect();
    let deps_canon: BTreeSet<PathBuf> = dependencies.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::from([normalize_lexical(&cwd.join(input))]);

    // Clang emits SDKSettings.json and content-flagged config files in `-MD` without `-dI` lines.
    // The SDK root may come from an explicit `-isysroot` flag or the driver's implicit `-cc1 -isysroot`.
    let stderr_str = std::str::from_utf8(stderr).ok()?;
    let implicit_sysroot = stderr_str.lines().find_map(|line| {
        let mut toks = line.split_whitespace();
        while let Some(tok) = toks.next() {
            if tok == "-isysroot" {
                return toks.next().map(|s| cwd.join(s.trim_matches('"')));
            }
        }
        None
    });
    for sys in [isysroot.map(Path::to_path_buf), implicit_sysroot].into_iter().flatten() {
        let settings = normalize_lexical(&sys.join("SDKSettings.json"));
        if let Ok(sc) = fs::canonicalize(&settings)
            && deps_canon.contains(&sc)
        {
            search.pin(&settings, false)?;
            seen.insert(settings);
        }
    }
    for cp in content_paths {
        let norm = normalize_lexical(cp);
        if let Ok(cc) = fs::canonicalize(&norm)
            && deps_canon.contains(&cc)
        {
            search.pin(&norm, false)?;
            seen.insert(norm);
        }
    }

    let mut stack: Vec<(PathBuf, Option<usize>)> = vec![(normalize_lexical(&cwd.join(input)), None)];
    let mut pending_root: Option<(PathBuf, Option<usize>)> = None;
    for line in std::str::from_utf8(stdout).ok()?.lines() {
        let Some(directive) = line.strip_prefix('#') else { continue };
        if let Some(marker) = directive.strip_prefix(' ')
            && marker.starts_with(|c: char| c.is_ascii_digit())
        {
            let (_, rest) = marker.split_once('"')?;
            let (file, flags) = rest.split_once('"')?;
            let is_virtual = matches!(file, "<built-in>" | "<command line>");
            let fpath = if is_virtual { PathBuf::from(file) } else { normalize_lexical(&cwd.join(file)) };
            match flags.split_whitespace().next() {
                Some("1") => {
                    let r_idx = if !is_virtual
                        && let Some((ref ppath, pidx)) = pending_root
                        && fs::canonicalize(ppath).ok() == fs::canonicalize(&fpath).ok()
                    {
                        pidx
                    } else {
                        None
                    };
                    if !is_virtual {
                        pending_root = None;
                    }
                    stack.push((fpath.clone(), r_idx));
                }
                Some("2") => {
                    stack.pop()?;
                }
                _ => {}
            }
            let top = &stack.last()?.0;
            if is_virtual {
                if top != &fpath {
                    return None;
                }
            } else if top != &fpath && fs::canonicalize(top).ok() != fs::canonicalize(&fpath).ok() {
                return None;
            }
        } else if let Some(include) = directive.strip_suffix(" /* clang -E -dI */") {
            let (is_next, spelling) = if let Some(s) = include.strip_prefix("include_next ") {
                (true, s)
            } else if let Some(s) = include.strip_prefix("include ").or_else(|| include.strip_prefix("import ")) {
                (false, s)
            } else {
                return None;
            };
            let (is_quoted, raw_name) = if let Some(name) = spelling.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                (false, name)
            } else if let Some(name) = spelling.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                (true, name)
            } else {
                return None;
            };
            let (parent_path, parent_idx) = stack.last()?.clone();
            let (resolved, root_idx) = if parent_path == Path::new("<built-in>") {
                // Forced `-include <path>` resolves from cwd first, then search roots.
                let origin = is_quoted.then_some(cwd);
                search.resolve_from(&roots, 0, origin, Path::new(raw_name))?
            } else if is_next {
                let idx = match parent_idx {
                    Some(i) => i,
                    None => find_enclosing_root(&roots, &parent_path)?,
                };
                search.resolve_from(&roots, idx + 1, None, Path::new(raw_name))?
            } else {
                let origin = if is_quoted {
                    let pc = fs::canonicalize(&parent_path).ok()?;
                    if !deps_canon.contains(&pc) {
                        return None;
                    }
                    parent_path.parent()
                } else {
                    None
                };
                search.resolve_from(&roots, 0, origin, Path::new(raw_name))?
            };
            let norm = normalize_lexical(&resolved);
            seen.insert(norm.clone());
            pending_root = Some((norm, root_idx));
        } else if directive.starts_with("include") || directive.starts_with("import") {
            return None;
        }
    }
    if stack.len() != 1 {
        return None;
    }
    Some(TraceState { search, roots, cwd: cwd.to_path_buf(), seen, probed: BTreeSet::new(), dependencies })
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
            trace(&cwd, input, &deps, txt, d, sdk, None, &[]).and_then(TraceState::finish)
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
        let dirs = b"#include \"...\" search starts here:\n#include <...> search starts here:\n r1\n r2\n r3\nEnd of search list.\n";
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
        let deps = vec![
            "input.cc".to_string(),
            "gen/stamp.h".to_string(),
            "r1/stdint.h".to_string(),
            "r3/stdint.h".to_string(),
        ];
        let search = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[])
            .and_then(TraceState::finish)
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

        // Active probe present in `-MD` passes; inactive probe absent from `-MD` also passes and is pinned.
        let deps = vec!["input.cc".to_string(), "inc/active.h".to_string()];
        let mut st = trace(&cwd, Path::new("input.cc"), &deps, trace_text, dirs, None, None, &[]).unwrap();
        st.record_probe(&input, &active_probe).unwrap();
        st.record_probe(&input, &inactive_probe).unwrap();
        let search = st.finish().expect("active and inactive probes should finish cleanly");
        assert!(search.unchanged());
        fs::remove_file(&inactive).unwrap();
        assert!(!search.unchanged(), "deleting pinned inactive-branch probe must invalidate trace");
        fs::write(&inactive, []).unwrap();

        // Unexplained extra file in `-MD` still fails closed.
        let deps_extra = vec!["input.cc".to_string(), "inc/active.h".to_string(), "inc/extra.h".to_string()];
        let mut st_extra = trace(&cwd, Path::new("input.cc"), &deps_extra, trace_text, dirs, None, None, &[]).unwrap();
        st_extra.record_probe(&input, &active_probe).unwrap();
        assert!(st_extra.finish().is_none(), "unexplained dep in -MD must fail closed");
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
        let trace_text = concat!(
            "# 1 \"input.cc\"\n",
            "#include <ios> /* clang -E -dI */\n",
            "# 1 \"r2/ios\" 1\n",
            "# 2 \"input.cc\" 2\n",
        );
        let deps = vec!["input.cc".to_string(), "r2/ios".to_string()];
        let search = trace(&cwd, Path::new("input.cc"), &deps, trace_text.as_bytes(), dirs, None, None, &[])
            .and_then(TraceState::finish)
            .expect("directory matching header name in r1 should continue to r2/ios");
        assert!(search.unchanged());
        fs::remove_dir(cwd.join("r1/ios")).unwrap();
        fs::write(cwd.join("r1/ios"), []).unwrap();
        assert!(!search.unchanged(), "replacing r1/ios dir with a file must invalidate trace");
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
            .and_then(TraceState::finish)
            .expect("relative ../ include should resolve across non-framework roots");
        assert!(search.unchanged());
        fs::create_dir_all(cwd.join("dir1/shared")).unwrap();
        fs::write(cwd.join("dir1/shared/cfg.h"), []).unwrap();
        assert!(!search.unchanged(), "creating shadowing dir1/shared/cfg.h must invalidate trace");
        fs::remove_dir_all(cwd).unwrap();
    }
}
