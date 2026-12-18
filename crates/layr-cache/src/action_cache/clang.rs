//! Clang's framework search adapter. Use the driver's search list (-v) and the
//! expanded include spellings (-dI) from the same preprocessing invocation.
//! A depfile alone doesn't say which *missing* bundles could change the result.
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
            matches!(a.as_str(), "-I-" | "-imacros" | "-include")
                || a.starts_with("-iframeworkwithsysroot")
                || a.starts_with("-isystem-after")
                || a.contains("__has_include")
                || hidden_probe(a)
        })
}

// Unsuccessful file queries and user-supplied line markers cannot be
// reconstructed from -dI. Account for token pasting and line splicing too.
pub(crate) fn hidden_probe(text: &str) -> bool {
    if text.contains("__has_embed") || text.contains("##") || text.contains("%:") || text.contains("??") {
        return true;
    }
    text.split(['\r', '\n']).any(|line| {
        // GNU linemarkers can even imitate a balanced pair of file enter/leave
        // markers. Comments or continuations after '#' can hide the command.
        for rest in line.split('#').skip(1) {
            let cmd = rest.trim_start();
            if cmd.starts_with("line") || cmd.starts_with(['/', '\\']) || cmd.starts_with(|c: char| c.is_ascii_digit()) {
                return true;
            }
        }
        line.trim_end()
            .strip_suffix('\\')
            .is_some_and(|prefix| prefix.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '#' | '%' | ':')))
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

struct Root {
    path: PathBuf,
    framework: bool,
    quote_only: bool,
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
        path.is_file().then_some(true)
    }

    fn resolve(&mut self, roots: &[Root], origin: Option<&Path>, name: &Path) -> Option<PathBuf> {
        if name.components().any(|p| !matches!(p, Component::Normal(_))) {
            return None;
        }
        if let Some(dir) = origin
            && self.has_header(dir, name)?
        {
            return Some(dir.join(name));
        }
        let mut parts = name.components();
        let first = parts.next()?.as_os_str().to_str()?;
        let tail = parts.as_path();
        let mut bound = false;
        for root in roots {
            if root.quote_only && origin.is_none() {
                continue;
            }
            if !root.framework {
                if self.has_header(&root.path, name)? {
                    return Some(root.path.join(name));
                }
            } else if !bound && !tail.as_os_str().is_empty() {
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
                            return Some(dir.join(tail));
                        }
                    }
                }
            }
        }
        None
    }
}

pub(crate) fn trace(
    cwd: &Path,
    input: &Path,
    deps: &[String],
    stdout: &[u8],
    stderr: &[u8],
    sdk: Option<&str>,
) -> Option<Search> {
    let mut search = Search::default();
    // An absent SDKROOT can be ignored without any diagnostic from the driver.
    if let Some(root) = sdk.map(Path::new).filter(|p| p.is_absolute())
        && search.exists(root)?
    {
        search.pin(root, true)?;
    }
    let roots = search.roots(cwd, std::str::from_utf8(stderr).ok()?)?;
    let dependencies: BTreeSet<_> = deps.iter().map(|p| cwd.join(p)).collect();
    let mut seen = BTreeSet::from([cwd.join(input)]);
    let mut stack = vec![cwd.join(input)];
    for line in std::str::from_utf8(stdout).ok()?.lines() {
        let Some(directive) = line.strip_prefix('#') else { continue };
        if let Some(marker) = directive.strip_prefix(' ')
            && marker.starts_with(|c: char| c.is_ascii_digit())
        {
            // #line can rename a file without changing the physical directory
            // used for quoted includes. Accept only consistent enter/leave markers.
            let (_, rest) = marker.split_once('"')?;
            let (file, flags) = rest.split_once('"')?;
            match flags.split_whitespace().next() {
                Some("1") => stack.push(cwd.join(file)),
                Some("2") => {
                    stack.pop()?;
                }
                _ => {}
            }
            if stack.last()? != &cwd.join(file) {
                return None;
            }
        } else if let Some(include) = directive.strip_suffix(" /* clang -E -dI */") {
            let spelling = include.strip_prefix("include ").or_else(|| include.strip_prefix("import "))?;
            let (origin, name) = if let Some(name) = spelling.strip_prefix('<') {
                (None, name.strip_suffix('>')?)
            } else {
                let parent = stack.last().filter(|p| dependencies.contains(*p))?.parent()?;
                (Some(parent), spelling.strip_prefix('"')?.strip_suffix('"')?)
            };
            let path = search.resolve(&roots, origin, Path::new(name))?;
            seen.insert(path);
        } else if directive.starts_with("include") || directive.starts_with("import") {
            return None;
        }
    }
    // Fail closed on incomplete output, subframeworks and unknown spellings.
    if seen != dependencies || stack.len() != 1 {
        return None;
    }
    for path in &dependencies {
        search.pin(path, false)?;
    }
    Some(search)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unobservable_file_queries_require_preprocessing() {
        for query in [
            "__has_embed(\"data\")",
            "__has_\\\ninclude",
            "__has_\\\rinclude",
            "a ## b",
            "%:%:",
            "??=??=",
            "# 18 \"query.c\" 1",
            "#line 18",
            "#/**/ 18",
        ] {
            assert!(hidden_probe(query));
        }
        assert!(!hidden_probe("#define VALUE \\\n42"));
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
        let search = trace(&cwd, input, &deps, trace_text.as_bytes(), dirs, None).unwrap();
        assert_eq!(
            search.absent,
            BTreeSet::from([cwd.join("early/Foo.framework"), cwd.join("late/Foo.framework/.system_framework"),])
        );
        assert!(search.unchanged());
        assert!(trace(&cwd, input, &deps, b"", dirs, None).is_none());
        assert!(trace(&cwd, input, &deps, trace_text.as_bytes(), b"", None).is_none());
        let sdk = cwd.join("sdk").display().to_string();
        let with_sdk = || trace(&cwd, input, &deps, trace_text.as_bytes(), dirs, Some(&sdk)).unwrap();
        let absent_sdk = with_sdk();
        fs::create_dir(&sdk).unwrap();
        assert!(!absent_sdk.unchanged());
        let present_sdk = with_sdk();
        fs::remove_dir(&sdk).unwrap();
        assert!(!present_sdk.unchanged());

        fs::create_dir(cwd.join("early (framework directory)")).unwrap();
        assert!(trace(&cwd, input, &deps, trace_text.as_bytes(), dirs, None).is_none());
        fs::create_dir(cwd.join("early/Foo.framework")).unwrap();
        assert!(!search.unchanged());
        fs::remove_dir_all(cwd).unwrap();
    }
}
