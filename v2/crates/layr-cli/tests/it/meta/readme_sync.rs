//! Living README synchronization guard (real `syn` AST, zero regexes).
//!
//! Verifies:
//! 1. `tests/it/README.md`, every pillar `README.md`, and every area `README.md` exist.
//! 2. Every area `README.md` has `<!-- tests:begin -->` .. `<!-- tests:end -->` in exact
//!    sync with `#[test]` fns and `backends!(...)` macro invocations in its `.rs` modules.
//!    Run with `UPDATE_EXPECT=1` to update tables atomically in place.
//! 3. Every backticked `v2/...` path listed under `## Code` exists on disk.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use layr_testkit::TestConfig;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Ident, ItemFn, ItemMacro, Lit, Token};

const PILLARS: &[&str] = &["caches", "fs", "network", "surface", "vcs", "workflows"];
const BEGIN_MARKER: &str = "<!-- tests:begin -->";
const END_MARKER: &str = "<!-- tests:end -->";

fn manifest_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn it_root() -> PathBuf {
    manifest_dir().join("tests/it")
}

fn repo_root() -> PathBuf {
    // v2/crates/layr-cli -> v2/crates -> v2 -> repo root
    manifest_dir()
        .ancestors()
        .nth(3)
        .expect("repo root")
        .to_path_buf()
}

struct BackendsArgs {
    prefix: Ident,
    backends: Vec<Ident>,
}

impl Parse for BackendsArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let prefix: Ident = input.parse()?;
        let _comma1: Token![,] = input.parse()?;
        let content;
        syn::bracketed!(content in input);
        let list: Punctuated<Ident, Token![,]> =
            content.parse_terminated(Ident::parse, Token![,])?;
        let _comma2: Token![,] = input.parse()?;
        let _runner: syn::Path = input.parse()?;
        let _trailing: Option<Token![,]> = input.parse()?;
        Ok(Self {
            prefix,
            backends: list.into_iter().collect(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DiscoveredTest {
    module: String,
    name: String,
    description: String,
}

fn first_doc_line(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let Ok(nv) = attr.meta.require_name_value()
            && let Expr::Lit(el) = &nv.value
            && let Lit::Str(s) = &el.lit
        {
            let trimmed = s.value().trim().to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        let segs: Vec<String> = a.path().segments.iter().map(|s| s.ident.to_string()).collect();
        matches!(
            segs.as_slice(),
            [t] if t == "test"
        ) || matches!(
            segs.as_slice(),
            [a, b] if (a == "tokio" || a == "core" || a == "std") && b == "test"
        )
    })
}

struct TestCollector {
    module: String,
    tests: Vec<DiscoveredTest>,
}

impl<'ast> Visit<'ast> for TestCollector {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_test_attr(&node.attrs) {
            let name = node.sig.ident.to_string();
            let description = first_doc_line(&node.attrs)
                .unwrap_or_else(|| name.replace('_', " "))
                .replace('|', "\\|");
            self.tests.push(DiscoveredTest {
                module: self.module.clone(),
                name,
                description,
            });
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_macro(&mut self, node: &'ast ItemMacro) {
        let is_backends = node
            .mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "backends");
        if is_backends
            && let Ok(parsed) = syn::parse2::<BackendsArgs>(node.mac.tokens.clone())
        {
            let doc = first_doc_line(&node.attrs);
            for b in parsed.backends {
                let name = format!("{}::{}", parsed.prefix, b);
                let description = doc
                    .clone()
                    .unwrap_or_else(|| format!("{} {}", parsed.prefix, b).replace('_', " "))
                    .replace('|', "\\|");
                self.tests.push(DiscoveredTest {
                    module: self.module.clone(),
                    name,
                    description,
                });
            }
        }
        visit::visit_item_macro(self, node);
    }
}

fn discover_tests_in_area(area_dir: &Path) -> Vec<DiscoveredTest> {
    let mut out = Vec::new();
    let mut entries: Vec<PathBuf> = fs::read_dir(area_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();

    // Also collect any tests declared directly inside the area's `mod.rs`.
    let area_mod_rs = area_dir.join("mod.rs");
    if area_mod_rs.is_file() {
        let mod_src = fs::read_to_string(&area_mod_rs).unwrap();
        let parsed = syn::parse_file(&mod_src)
            .unwrap_or_else(|e| panic!("syn parse failed for {}: {e}", area_mod_rs.display()));
        let mut collector = TestCollector {
            module: "mod".into(),
            tests: Vec::new(),
        };
        collector.visit_file(&parsed);
        out.extend(collector.tests);
    }

    for path in entries {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("rs")
            && path.file_name().and_then(|n| n.to_str()) != Some("mod.rs")
        {
            let module = path.file_stem().unwrap().to_string_lossy().into_owned();
            let src = fs::read_to_string(&path).unwrap();
            let parsed = syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("syn parse failed for {}: {e}", path.display()));
            let mut collector = TestCollector { module, tests: Vec::new() };
            collector.visit_file(&parsed);
            out.extend(collector.tests);
        } else if meta.is_dir() && path.join("mod.rs").is_file() {
            let sub_mod = path.file_name().unwrap().to_string_lossy().into_owned();
            for mut t in discover_tests_in_area(&path) {
                t.module = if t.module == "mod" {
                    sub_mod.clone()
                } else {
                    format!("{sub_mod}::{}", t.module)
                };
                out.push(t);
            }
        }
    }
    out.sort();
    out
}

fn render_table(tests: &[DiscoveredTest]) -> String {
    let mut out = String::new();
    out.push_str("| Module | Test | Description |\n");
    out.push_str("|---|---|---|\n");
    if tests.is_empty() {
        out.push_str("| — | — | No scenarios yet |\n");
        return out;
    }
    for t in tests {
        out.push_str(&format!("| `{}` | `{}` | {} |\n", t.module, t.name, t.description));
    }
    out
}

fn atomic_write(path: &Path, content: &str) {
    let parent = path.parent().expect("readme parent");
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .unwrap_or_else(|e| panic!("create temp {}: {e}", tmp.display()));
    if let Err(e) = f.write_all(content.as_bytes()).and_then(|()| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        panic!("write temp {}: {e}", tmp.display());
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        panic!("rename {} -> {}: {e}", tmp.display(), path.display());
    }
}

fn extract_code_section_paths(readme: &str) -> Vec<String> {
    let mut in_code = false;
    let mut paths = Vec::new();
    for line in readme.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("## ") {
            in_code = trimmed == "## Code";
            continue;
        }
        if !in_code {
            continue;
        }
        // Extract backtick-delimited spans on this line (`v2/...`).
        let mut rest = trimmed;
        while let Some(start) = rest.find('`') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find('`') else { break };
            let span = &rest[..end];
            if span.starts_with("v2/") {
                paths.push(span.to_string());
            }
            rest = &rest[end + 1..];
        }
    }
    paths
}

#[test]
fn scenario_readmes_tables_and_code_links_stay_in_sync() {
    let root = it_root();
    let repo = repo_root();
    let scenarios = root.join("scenarios");

    let top_readme = fs::read_to_string(root.join("README.md"))
        .expect("tests/it/README.md must exist");
    for pillar in PILLARS {
        assert!(
            top_readme.contains(pillar),
            "tests/it/README.md must mention pillar '{pillar}'"
        );
    }

    let mut errors = Vec::new();
    let update = TestConfig::current().update_expect;

    for pillar in PILLARS {
        let pillar_dir = scenarios.join(pillar);
        if !pillar_dir.join("README.md").is_file() {
            errors.push(format!("missing pillar README: {}", pillar_dir.join("README.md").display()));
        }
        let mut areas: Vec<PathBuf> = fs::read_dir(&pillar_dir)
            .unwrap()
            .filter_map(|e| {
                let p = e.ok()?.path();
                p.is_dir().then_some(p)
            })
            .collect();
        areas.sort();

        for area_dir in areas {
            let readme_path = area_dir.join("README.md");
            let Ok(raw) = fs::read_to_string(&readme_path) else {
                errors.push(format!("missing area README: {}", readme_path.display()));
                continue;
            };

            // 1. Validate `## Code` backticked `v2/...` paths exist inside the repository (no `..` escape).
            let canon_repo = fs::canonicalize(&repo).unwrap_or_else(|_| repo.clone());
            for rel in extract_code_section_paths(&raw) {
                if rel.split('/').any(|seg| seg == "..") {
                    errors.push(format!(
                        "{}: `## Code` path `{rel}` must not use `..` traversal",
                        readme_path.display()
                    ));
                    continue;
                }
                let target = repo.join(&rel);
                match fs::canonicalize(&target) {
                    Ok(canon) if canon.starts_with(&canon_repo) => {}
                    Ok(_) => errors.push(format!(
                        "{}: `## Code` path `{rel}` escapes repository root",
                        readme_path.display()
                    )),
                    Err(_) => errors.push(format!(
                        "{}: `## Code` references missing path `{rel}`",
                        readme_path.display()
                    )),
                }
            }

            // 2. Validate or update `<!-- tests:begin -->` .. `<!-- tests:end -->` table (exactly one pair).
            if raw.matches(BEGIN_MARKER).count() != 1 || raw.matches(END_MARKER).count() != 1 {
                errors.push(format!(
                    "{}: must contain exactly one `{BEGIN_MARKER}` and one `{END_MARKER}`",
                    readme_path.display()
                ));
                continue;
            }
            let begin_idx = raw.find(BEGIN_MARKER).unwrap();
            let after_begin = begin_idx + BEGIN_MARKER.len();
            let Some(rel_end) = raw[after_begin..].find(END_MARKER) else {
                errors.push(format!("{}: `{END_MARKER}` must follow `{BEGIN_MARKER}`", readme_path.display()));
                continue;
            };
            let end_idx = after_begin + rel_end;

            let discovered = discover_tests_in_area(&area_dir);
            let expected_inner = format!("\n{}", render_table(&discovered));
            let actual_inner = &raw[after_begin..end_idx];

            if actual_inner != expected_inner {
                if update {
                    let mut updated = String::with_capacity(raw.len() + expected_inner.len());
                    updated.push_str(&raw[..after_begin]);
                    updated.push_str(&expected_inner);
                    updated.push_str(&raw[end_idx..]);
                    atomic_write(&readme_path, &updated);
                } else {
                    errors.push(format!(
                        "{}: test table out of sync with AST-discovered tests (run with UPDATE_EXPECT=1)",
                        readme_path.display()
                    ));
                }
            }
        }
    }

    assert!(
        errors.is_empty(),
        "README sync check failed:\n  - {}",
        errors.join("\n  - ")
    );
}

#[test]
fn syn_discovers_backends_macro_and_normal_tests() {
    let src = r#"
        /// First doc line.
        /// Second line ignored.
        #[test]
        fn alpha_case() {}

        /// Matrix contract.
        layr_testkit::backends!(matrix_case, [plain, btrfs], run_fn);
    "#;
    let parsed = syn::parse_file(src).unwrap();
    let mut c = TestCollector { module: "demo".into(), tests: Vec::new() };
    c.visit_file(&parsed);
    let names: Vec<(&str, &str)> = c
        .tests
        .iter()
        .map(|t| (t.name.as_str(), t.description.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("alpha_case", "First doc line."),
            ("matrix_case::plain", "Matrix contract."),
            ("matrix_case::btrfs", "Matrix contract."),
        ]
    );
}
