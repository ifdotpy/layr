//! Scenario hierarchy, Cost-counter instrumentation, and anti-bypass lint hygiene guards
//! (real `syn` AST, zero regexes).
//!
//! Enforces:
//! 1. Closed 6-pillar list under `tests/it/scenarios/` (`caches`, `fs`, `network`, `surface`,
//!    `vcs`, `workflows`) and max directory depth `<= 3`, with 1:1 `mod` bijection.
//! 2. Unconditional `mod contracts;` in `tests/it/main.rs` (compile-time `Leaf` + `NetOp` totality
//!    lives in `tests/it/contracts/mod.rs`).
//! 3. Every `layr_objects::cost::Cost::ALL` counter has an active production `inc`/`add` site.
//! 4. Production code never suppresses `clippy::disallowed_methods` via `#[allow(...)]` or broad
//!    `clippy::all` / `clippy::style` / `clippy::restriction` / `warnings` directives.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use layr_objects::cost::Cost;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprCall, ExprPath, ImplItemFn, Item, ItemConst, ItemFn, ItemImpl, ItemMod, ItemStatic, ItemTrait,
    TraitItemFn,
};

use super::{PILLARS as CLOSED_PILLARS, manifest_dir};

const MAX_SCENARIO_DIR_DEPTH: usize = 3;

fn scenarios_root() -> PathBuf {
    manifest_dir().join("tests/it/scenarios")
}

fn v2_crates_root() -> PathBuf {
    manifest_dir().parent().expect("crates").to_path_buf()
}

fn declared_child_mods(mod_rs: &Path, errors: &mut Vec<String>) -> BTreeSet<String> {
    let src = fs::read_to_string(mod_rs).unwrap_or_else(|e| panic!("read {}: {e}", mod_rs.display()));
    let file = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", mod_rs.display()));
    if file.attrs.iter().any(is_permanently_disabled_cfg) {
        errors.push(format!("{}: permanently-disabled `#![cfg(any())]` on mod.rs is forbidden", mod_rs.display()));
    }
    let mut mods = BTreeSet::new();
    for item in file.items {
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            for attr in &m.attrs {
                if attr.path().is_ident("path") {
                    errors.push(format!("{}: `#[path]` on scenario module `{}` is forbidden", mod_rs.display(), m.ident));
                }
                if attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr") {
                    errors.push(format!(
                        "{}: conditional `#[cfg]` on scenario module `{}` is forbidden",
                        mod_rs.display(),
                        m.ident
                    ));
                }
            }
            let raw = m.ident.to_string();
            mods.insert(raw.strip_prefix("r#").unwrap_or(&raw).to_string());
        }
    }
    mods
}

fn check_dir_depth_and_orphans(dir: &Path, depth: usize, errors: &mut Vec<String>) {
    if depth > MAX_SCENARIO_DIR_DEPTH {
        errors.push(format!("scenario directory exceeds max depth {MAX_SCENARIO_DIR_DEPTH}: {}", dir.display()));
    }
    let mod_rs = dir.join("mod.rs");
    if !mod_rs.is_file() {
        errors.push(format!("missing mod.rs in {}", dir.display()));
        return;
    }
    let declared = declared_child_mods(&mod_rs, errors);
    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            errors.push(format!("unexpected symlink under scenarios/: {}", path.display()));
            continue;
        }
        if (depth == 0 && name == "_template") || name == "mod.rs" || name == "README.md" {
            continue;
        }
        if meta.is_dir() {
            if name == "snapshots" {
                if depth < 2 {
                    errors.push(format!("snapshots/ only permitted at depth >= 2: {}", path.display()));
                    continue;
                }
                for snap_entry in fs::read_dir(&path).unwrap() {
                    let sp = snap_entry.unwrap().path();
                    let sm = fs::symlink_metadata(&sp).unwrap();
                    if !sm.is_file() || sp.extension().and_then(|e| e.to_str()) != Some("snap") {
                        errors.push(format!("snapshots/ may contain only .snap files: {}", sp.display()));
                    }
                }
                continue;
            }
            on_disk.insert(name);
            check_dir_depth_and_orphans(&path, depth + 1, errors);
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let src = fs::read_to_string(&path).unwrap();
            let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
            if parsed.attrs.iter().any(is_permanently_disabled_cfg) {
                errors.push(format!("{}: permanently-disabled `#![cfg(any())]` is forbidden", path.display()));
            }
            on_disk.insert(path.file_stem().unwrap().to_string_lossy().into_owned());
        }
    }
    for orphan in on_disk.difference(&declared) {
        errors.push(format!("orphan module '{orphan}' in {} not declared in mod.rs", dir.display()));
    }
    for missing in declared.difference(&on_disk) {
        errors.push(format!("mod.rs in {} declares missing module '{missing}'", dir.display()));
    }
}

#[test]
fn closed_pillar_list_depth_cap_and_no_orphan_scenario_files() {
    let it_dir = manifest_dir().join("tests/it");
    let it_main_ast = syn::parse_file(&fs::read_to_string(it_dir.join("main.rs")).unwrap()).unwrap();
    let has_contracts = it_main_ast
        .items
        .iter()
        .any(|i| matches!(i, Item::Mod(m) if m.ident == "contracts" && m.content.is_none() && m.attrs.is_empty()));
    assert!(has_contracts, "tests/it/main.rs must contain an attribute-free `mod contracts;`");

    let mut expected_entries: BTreeSet<String> = ["README.md".into(), "main.rs".into()].into_iter().collect();
    for item in &it_main_ast.items {
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            let name = m.ident.to_string();
            expected_entries.insert(if it_dir.join(&name).is_dir() { name } else { format!("{name}.rs") });
        }
    }
    let top_entries: BTreeSet<String> =
        fs::read_dir(&it_dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(top_entries, expected_entries, "tests/it/ entries must match `mod` declarations in tests/it/main.rs");

    let root = scenarios_root();
    let mut actual_pillars = Vec::new();
    for entry in fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "_template" || name == "mod.rs" || name == "README.md" {
            continue;
        }
        assert!(entry.path().is_dir(), "unexpected non-directory under scenarios/: {}", entry.path().display());
        actual_pillars.push(name);
    }
    actual_pillars.sort();
    let expected: Vec<String> = CLOSED_PILLARS.iter().map(|s| s.to_string()).collect();
    assert_eq!(actual_pillars, expected, "scenarios/ must contain ONLY the closed 6-pillar set");

    let mut errors = Vec::new();
    check_dir_depth_and_orphans(&root, 0, &mut errors);
    assert!(errors.is_empty(), "scenario hierarchy hygiene check failed:\n  - {}", errors.join("\n  - "));
}

fn is_permanently_disabled_cfg(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let mut disabled = false;
    let _ = attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("any") && meta.input.peek(syn::token::Paren) {
            let inner;
            syn::parenthesized!(inner in meta.input);
            if inner.is_empty() {
                disabled = true;
            }
        }
        Ok(())
    });
    disabled
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProdCfg {
    True,
    False,
    Unknown,
}

impl ProdCfg {
    fn not(self) -> Self {
        match self {
            ProdCfg::True => ProdCfg::False,
            ProdCfg::False => ProdCfg::True,
            ProdCfg::Unknown => ProdCfg::Unknown,
        }
    }
    fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (ProdCfg::False, _) | (_, ProdCfg::False) => ProdCfg::False,
            (ProdCfg::True, ProdCfg::True) => ProdCfg::True,
            _ => ProdCfg::Unknown,
        }
    }
    fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (ProdCfg::True, _) | (_, ProdCfg::True) => ProdCfg::True,
            (ProdCfg::False, ProdCfg::False) => ProdCfg::False,
            _ => ProdCfg::Unknown,
        }
    }
}

fn eval_cfg_ast(meta: &syn::Meta) -> ProdCfg {
    match meta {
        syn::Meta::Path(p) => {
            if p.is_ident("test") {
                ProdCfg::False
            } else {
                ProdCfg::Unknown
            }
        }
        syn::Meta::NameValue(_) => ProdCfg::Unknown,
        syn::Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            else {
                return ProdCfg::Unknown;
            };
            if list.path.is_ident("all") {
                nested.iter().fold(ProdCfg::True, |acc, m| acc.and(eval_cfg_ast(m)))
            } else if list.path.is_ident("any") {
                nested.iter().fold(ProdCfg::False, |acc, m| acc.or(eval_cfg_ast(m)))
            } else if list.path.is_ident("not") {
                nested.first().map(eval_cfg_ast).unwrap_or(ProdCfg::Unknown).not()
            } else {
                ProdCfg::Unknown
            }
        }
    }
}

fn is_test_attr(attr: &Attribute) -> bool {
    if attr.path().is_ident("test") {
        return true;
    }
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let Ok(nested) = attr.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated) else {
        return false;
    };
    nested.len() == 1 && eval_cfg_ast(&nested[0]) == ProdCfg::False
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_test_attr)
}

macro_rules! skip_test_visit {
    ($($method:ident => $ty:ty),+ $(,)?) => {
        $(
            fn $method(&mut self, node: &'ast $ty) {
                if !has_test_attr(&node.attrs) {
                    visit::$method(self, node);
                }
            }
        )+
    };
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_rs_files(&path, out);
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_cost_counter_is_instrumented_and_disallowed_methods_cannot_be_broadly_suppressed() {
    struct ProdAuditor {
        seen: BTreeSet<String>,
        errors: Vec<String>,
        file: String,
    }
    impl ProdAuditor {
        fn collect_cost(expr: &Expr, out: &mut BTreeSet<String>) {
            match expr {
                Expr::Path(ExprPath { path, .. }) => {
                    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
                    if let Some(w) = segs.windows(2).find(|w| w[0] == "Cost") {
                        out.insert(w[1].clone());
                    }
                }
                Expr::Group(g) => Self::collect_cost(&g.expr, out),
                Expr::Paren(p) => Self::collect_cost(&p.expr, out),
                Expr::If(i) => {
                    if let Some(syn::Stmt::Expr(e, None)) = i.then_branch.stmts.last() {
                        Self::collect_cost(e, out);
                    }
                    if let Some((_, e)) = &i.else_branch {
                        Self::collect_cost(e, out);
                    }
                }
                _ => {}
            }
        }
    }
    impl<'ast> Visit<'ast> for ProdAuditor {
        skip_test_visit!(
            visit_item_mod => ItemMod,
            visit_item_fn => ItemFn,
            visit_item_impl => ItemImpl,
            visit_impl_item_fn => ImplItemFn,
            visit_item_trait => ItemTrait,
            visit_trait_item_fn => TraitItemFn,
            visit_item_const => ItemConst,
            visit_item_static => ItemStatic,
        );
        fn visit_attribute(&mut self, attr: &'ast Attribute) {
            if let syn::Meta::List(ml) = &attr.meta {
                let compact: String = ml.tokens.to_string().chars().filter(|c| !c.is_ascii_whitespace()).collect();
                let is_allow = attr.path().is_ident("allow");
                let is_allow_or_expect = is_allow || attr.path().is_ident("expect");
                let is_crate_test_attr = attr.path().is_ident("cfg_attr") && compact.starts_with("test,");
                if !is_crate_test_attr && is_allow && compact.contains("disallowed_methods") {
                    self.errors.push(format!("{}: use `#[expect(clippy::disallowed_methods)]`, never `#[allow]`", self.file));
                }
                if !is_crate_test_attr
                    && (compact.contains("clippy::style")
                        || compact.contains("clippy::all")
                        || compact.contains("clippy::restriction")
                        || (is_allow_or_expect && compact.split(',').any(|t| t == "warnings")))
                {
                    self.errors.push(format!("{}: broad lint suppression `{}` is forbidden", self.file, ml.tokens));
                }
            }
            visit::visit_attribute(self, attr);
        }
        fn visit_expr_call(&mut self, node: &'ast ExprCall) {
            if has_test_attr(&node.attrs) {
                return;
            }
            if let Expr::Path(ExprPath { path, .. }) = &*node.func
                && path.segments.last().is_some_and(|s| matches!(s.ident.to_string().as_str(), "inc" | "add"))
                && let Some(arg) = node.args.first()
            {
                Self::collect_cost(arg, &mut self.seen);
            }
            visit::visit_expr_call(self, node);
        }
    }

    let mut prod_files = Vec::new();
    for entry in fs::read_dir(v2_crates_root()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "layr-testkit" {
            continue;
        }
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut prod_files);
        }
    }
    let mut auditor = ProdAuditor { seen: BTreeSet::new(), errors: Vec::new(), file: String::new() };
    // `LayrProcs` is incremented directly in `layr-objects/src/cost.rs::attach`.
    auditor.seen.insert("LayrProcs".into());
    for path in prod_files {
        let norm = path.to_string_lossy().replace('\\', "/");
        if norm.ends_with("layr-objects/src/cost.rs") || norm.ends_with("_tests.rs") {
            continue;
        }
        let src = fs::read_to_string(&path).unwrap();
        let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
        if has_test_attr(&parsed.attrs) {
            continue;
        }
        auditor.file = norm;
        auditor.visit_file(&parsed);
    }
    assert!(auditor.errors.is_empty(), "lint suppression audit failed:\n  - {}", auditor.errors.join("\n  - "));
    let missing: Vec<String> = Cost::ALL.iter().map(|c| format!("{c:?}")).filter(|v| !auditor.seen.contains(v)).collect();
    assert!(missing.is_empty(), "Cost counters have no production inc()/add() call site: {missing:?}");
}

#[test]
fn cfg_predicate_classification_handles_nested_logic() {
    for (src, expected) in [
        ("#[cfg(test)] fn f() {}", true),
        ("#[cfg(all(test, not(feature = \"x\")))] fn f() {}", true),
        ("#[cfg(any())] fn f() {}", true),
        ("#[cfg(any(test, unix))] fn f() {}", false),
        ("#[cfg(not(test))] fn f() {}", false),
    ] {
        let file = syn::parse_file(src).unwrap();
        let Item::Fn(f) = &file.items[0] else { panic!("expected fn") };
        assert_eq!(has_test_attr(&f.attrs), expected, "{src}");
    }
}
