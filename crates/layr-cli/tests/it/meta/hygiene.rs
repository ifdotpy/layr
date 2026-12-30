//! Scenario hierarchy & Cost-counter hygiene guards (real `syn` AST, zero regexes).
//!
//! Enforces:
//! 1. Closed 6-pillar list under `tests/it/scenarios/` (`caches`, `fs`, `network`, `surface`,
//!    `vcs`, `workflows`) — no ad-hoc top-level folders.
//! 2. Max directory depth `<= 3` under `scenarios/` (`pillar/area/complex_scenario`).
//! 3. Zero orphan `.rs` files or unmounted subdirectories (1:1 unconditional `mod <name>;`
//!    bijection parsed via `syn`, rejecting `#[path]` and `#[cfg(...)]` smuggling).
//! 4. Every `layr_objects::cost::Cost::ALL` counter is actively incremented in production
//!    code (`cost::inc` / `cost::add` outside `#[cfg(test)]`).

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
                    errors.push(format!(
                        "{}: `#[path]` on scenario module `{}` is forbidden (directory hierarchy is SSOT)",
                        mod_rs.display(),
                        m.ident
                    ));
                }
                if attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr") {
                    errors.push(format!(
                        "{}: conditional `#[cfg]` on scenario module `{}` is forbidden (gate inside the test instead)",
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
                    errors.push(format!(
                        "snapshots/ directory is only permitted inside area/scenario dirs (depth >= 2): {}",
                        path.display()
                    ));
                    continue;
                }
                // Co-located `insta` snapshot directories may contain ONLY `.snap` files (no `.rs` or subdirs).
                for snap_entry in fs::read_dir(&path).unwrap() {
                    let sp = snap_entry.unwrap().path();
                    let sm = fs::symlink_metadata(&sp).unwrap();
                    if !sm.is_file() || sp.extension().and_then(|e| e.to_str()) != Some("snap") {
                        errors.push(format!("snapshots/ directory may contain only .snap files: {}", sp.display()));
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
                errors.push(format!("{}: permanently-disabled `#![cfg(any())]` on scenario file is forbidden", path.display()));
            }
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            on_disk.insert(stem);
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
    // Derive allowed top-level `tests/it/` entries directly from `tests/it/main.rs` `mod` lines
    // (+ `main.rs` and `README.md`) so no undeclared directory/file can bypass hygiene.
    let it_dir = manifest_dir().join("tests/it");
    let it_main_ast = syn::parse_file(&fs::read_to_string(it_dir.join("main.rs")).unwrap()).unwrap();
    let mut expected_entries: BTreeSet<String> = ["README.md".into(), "main.rs".into()].into_iter().collect();
    for item in &it_main_ast.items {
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            let name = m.ident.to_string();
            let disk = if it_dir.join(&name).is_dir() { name } else { format!("{name}.rs") };
            expected_entries.insert(disk);
        }
    }
    let top_entries: BTreeSet<String> =
        fs::read_dir(&it_dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(
        top_entries, expected_entries,
        "tests/it/ entries must match `mod` declarations in tests/it/main.rs (+ main.rs, README.md)"
    );

    let root = scenarios_root();
    let mut actual_pillars = Vec::new();
    for entry in fs::read_dir(&root).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "_template" || name == "mod.rs" || name == "README.md" {
            continue;
        }
        assert!(entry.path().is_dir(), "unexpected non-directory entry directly under scenarios/: {}", entry.path().display());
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

/// Three-valued logic for evaluating `#[cfg(...)]` under production compilation (`test = false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProdCfg {
    /// Definitely compiles in production (e.g., `not(test)`, `all()`).
    True,
    /// Definitely excluded in production (e.g., `test`, `all(test, not(feature = "x"))`, `any()`).
    False,
    /// Depends on platform/feature flags (may compile in production, e.g., `unix`, `feature = "x"`).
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

struct CostCallCollector {
    seen: BTreeSet<String>,
}

impl CostCallCollector {
    fn collect_variants_from_arg(expr: &Expr, out: &mut BTreeSet<String>) {
        match expr {
            Expr::Path(ExprPath { path, .. }) => {
                let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
                if let Some(w) = segs.windows(2).find(|w| w[0] == "Cost") {
                    out.insert(w[1].clone());
                }
            }
            Expr::Group(g) => Self::collect_variants_from_arg(&g.expr, out),
            Expr::Paren(p) => Self::collect_variants_from_arg(&p.expr, out),
            Expr::Block(b) => {
                if let Some(syn::Stmt::Expr(e, None)) = b.block.stmts.last() {
                    Self::collect_variants_from_arg(e, out);
                }
            }
            Expr::If(i) => {
                if let Some(syn::Stmt::Expr(e, None)) = i.then_branch.stmts.last() {
                    Self::collect_variants_from_arg(e, out);
                }
                if let Some((_, else_expr)) = &i.else_branch {
                    Self::collect_variants_from_arg(else_expr, out);
                }
            }
            Expr::Match(m) => {
                for arm in &m.arms {
                    Self::collect_variants_from_arg(&arm.body, out);
                }
            }
            _ => {}
        }
    }

    fn is_cost_record_callee(func: &Expr) -> bool {
        let Expr::Path(ExprPath { path, .. }) = func else {
            return false;
        };
        let Some(last) = path.segments.last() else {
            return false;
        };
        matches!(last.ident.to_string().as_str(), "inc" | "add")
    }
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

impl<'ast> Visit<'ast> for CostCallCollector {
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

    fn visit_stmt(&mut self, node: &'ast syn::Stmt) {
        let is_test = match node {
            syn::Stmt::Local(l) => has_test_attr(&l.attrs),
            syn::Stmt::Expr(e, _) => expr_has_test_attr(e),
            syn::Stmt::Macro(m) => has_test_attr(&m.attrs),
            syn::Stmt::Item(_) => false,
        };
        if is_test {
            return;
        }
        visit::visit_stmt(self, node);
    }

    fn visit_expr(&mut self, node: &'ast Expr) {
        if expr_has_test_attr(node) {
            return;
        }
        visit::visit_expr(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        if has_test_attr(&node.attrs) {
            return;
        }
        if Self::is_cost_record_callee(&node.func)
            && let Some(first_arg) = node.args.first()
        {
            Self::collect_variants_from_arg(first_arg, &mut self.seen);
        }
        visit::visit_expr_call(self, node);
    }
}

fn expr_has_test_attr(expr: &Expr) -> bool {
    match expr {
        Expr::Assign(e) => has_test_attr(&e.attrs),
        Expr::Async(e) => has_test_attr(&e.attrs),
        Expr::Await(e) => has_test_attr(&e.attrs),
        Expr::Binary(e) => has_test_attr(&e.attrs),
        Expr::Block(e) => has_test_attr(&e.attrs),
        Expr::Call(e) => has_test_attr(&e.attrs),
        Expr::Closure(e) => has_test_attr(&e.attrs),
        Expr::ForLoop(e) => has_test_attr(&e.attrs),
        Expr::Group(e) => has_test_attr(&e.attrs),
        Expr::If(e) => has_test_attr(&e.attrs),
        Expr::Let(e) => has_test_attr(&e.attrs),
        Expr::Loop(e) => has_test_attr(&e.attrs),
        Expr::Macro(e) => has_test_attr(&e.attrs),
        Expr::Match(e) => has_test_attr(&e.attrs),
        Expr::MethodCall(e) => has_test_attr(&e.attrs),
        Expr::Paren(e) => has_test_attr(&e.attrs),
        Expr::Path(e) => has_test_attr(&e.attrs),
        Expr::Return(e) => has_test_attr(&e.attrs),
        Expr::Try(e) => has_test_attr(&e.attrs),
        Expr::TryBlock(e) => has_test_attr(&e.attrs),
        Expr::Unsafe(e) => has_test_attr(&e.attrs),
        Expr::While(e) => has_test_attr(&e.attrs),
        _ => false,
    }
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
fn every_cost_counter_is_instrumented_in_production_code() {
    let crates_dir = v2_crates_root();
    let mut prod_files = Vec::new();
    for entry in fs::read_dir(&crates_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "layr-testkit" {
            continue;
        }
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut prod_files);
        }
    }

    let mut collector = CostCallCollector { seen: BTreeSet::new() };
    for path in prod_files {
        // Skip the definition file itself (`layr-objects/src/cost.rs`) and `*_tests.rs` test modules.
        if path.ends_with("layr-objects/src/cost.rs")
            || path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("_tests.rs"))
        {
            continue;
        }
        let src = fs::read_to_string(&path).unwrap();
        let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
        if has_test_attr(&parsed.attrs) {
            continue;
        }
        collector.visit_file(&parsed);
    }

    let missing: Vec<String> =
        Cost::ALL.iter().map(|c| format!("{c:?}")).filter(|variant| !collector.seen.contains(variant)).collect();
    assert!(
        missing.is_empty(),
        "Cost counters defined in layr-objects/src/cost.rs have no production inc()/add() call site: {missing:?}"
    );
}

fn check_contract_dir(
    dir: &Path,
    root: &Path,
    depth: usize,
    root_label: &str,
    expected_fn: &str,
    errors: &mut Vec<String>,
    leaves: &mut BTreeSet<String>,
) {
    let mod_rs = dir.join("mod.rs");
    if !mod_rs.is_file() {
        errors.push(format!("missing mod.rs in {}", dir.display()));
        return;
    }
    let mod_src = fs::read_to_string(&mod_rs).unwrap_or_else(|e| panic!("read {}: {e}", mod_rs.display()));
    let mod_ast = syn::parse_file(&mod_src).unwrap_or_else(|e| panic!("syn parse {}: {e}", mod_rs.display()));
    if !mod_ast.attrs.is_empty() {
        errors.push(format!("{}: attributes forbidden on {root_label}/ mod.rs", mod_rs.display()));
    }
    let mut declared = BTreeSet::new();
    for item in &mod_ast.items {
        match item {
            Item::Mod(m) if m.content.is_none() && m.attrs.is_empty() && matches!(m.vis, syn::Visibility::Inherited) => {
                let s = m.ident.to_string();
                declared.insert(s.strip_prefix("r#").unwrap_or(&s).to_string());
            }
            _ => errors.push(format!(
                "{}: {root_label}/**/mod.rs may contain ONLY plain private `mod <name>;` declarations",
                mod_rs.display()
            )),
        }
    }
    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            errors.push(format!("unexpected symlink under {root_label}/: {}", path.display()));
            continue;
        }
        if name == "mod.rs" || (depth == 0 && root_label == "costs" && name == "exempt.toml") {
            continue;
        }
        if meta.is_dir() {
            on_disk.insert(name);
            check_contract_dir(&path, root, depth + 1, root_label, expected_fn, errors, leaves);
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            on_disk.insert(stem);
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            leaves.insert(rel.strip_suffix(".rs").unwrap().to_string());
            let src = fs::read_to_string(&path).unwrap();
            let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
            if !parsed.attrs.is_empty() {
                errors.push(format!("{}: file-level attributes forbidden in {root_label}/", path.display()));
            }
            fn has_use_rename(tree: &syn::UseTree) -> bool {
                match tree {
                    syn::UseTree::Rename(_) => true,
                    syn::UseTree::Path(p) => has_use_rename(&p.tree),
                    syn::UseTree::Group(g) => g.items.iter().any(has_use_rename),
                    _ => false,
                }
            }
            fn use_tree_allowed(tree: &syn::UseTree) -> bool {
                if has_use_rename(tree) {
                    return false;
                }
                match tree {
                    syn::UseTree::Path(p) if p.ident == "layr_testkit" => true,
                    syn::UseTree::Path(p) if p.ident == "crate" => {
                        matches!(&*p.tree, syn::UseTree::Path(s) if s.ident == "support")
                    }
                    _ => false,
                }
            }
            let mut contract_tests = 0usize;
            for item in &parsed.items {
                match item {
                    Item::Use(u) => {
                        if !u.attrs.is_empty() || !use_tree_allowed(&u.tree) {
                            errors.push(format!(
                                "{}: {root_label}/ files may only `use crate::support::...` or `use layr_testkit::...` with no attributes",
                                path.display()
                            ));
                        }
                    }
                    Item::Fn(f) => {
                        if f.sig.ident != "contract" {
                            errors.push(format!(
                                "{}: only `#[test] fn contract()` is allowed in {root_label}/, found `{}`",
                                path.display(),
                                f.sig.ident
                            ));
                            continue;
                        }
                        if f.attrs.len() != 1 || !f.attrs[0].path().is_ident("test") {
                            errors.push(format!(
                                "{}: fn contract must carry ONLY `#[test]` (no #[should_panic]/#[ignore]/#[cfg])",
                                path.display()
                            ));
                        }
                        let is_direct_contract_call = match f.block.stmts.as_slice() {
                            [syn::Stmt::Expr(Expr::Call(call), _)] if call.attrs.is_empty() => match &*call.func {
                                Expr::Path(ExprPath { path: p, attrs, .. }) if attrs.is_empty() => {
                                    let segs: Vec<String> = p.segments.iter().map(|s| s.ident.to_string()).collect();
                                    segs == ["cost", expected_fn] || segs == ["layr_testkit", "cost", expected_fn]
                                }
                                _ => false,
                            },
                            _ => false,
                        };
                        if !is_direct_contract_call {
                            errors.push(format!(
                                "{}: fn contract body must be a single unconditional `cost::{expected_fn}(...)` call",
                                path.display()
                            ));
                        }
                        contract_tests += 1;
                    }
                    _ => errors.push(format!(
                        "{}: only `use` and `#[test] fn contract()` items are allowed in {root_label}/",
                        path.display()
                    )),
                }
            }
            if contract_tests != 1 {
                errors.push(format!("{}: expected exactly 1 `#[test] fn contract()`, found {contract_tests}", path.display()));
            }
        } else {
            errors.push(format!("unexpected file in {root_label}/: {}", path.display()));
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
fn costs_hierarchy_has_one_strict_contract_per_leaf_and_no_orphans() {
    let it_main = manifest_dir().join("tests/it/main.rs");
    let it_main_ast = syn::parse_file(&fs::read_to_string(&it_main).unwrap()).unwrap();
    let has_plain_mod_costs = it_main_ast
        .items
        .iter()
        .any(|item| matches!(item, Item::Mod(m) if m.ident == "costs" && m.content.is_none() && m.attrs.is_empty()));
    assert!(has_plain_mod_costs, "tests/it/main.rs must contain an attribute-free `mod costs;`");

    let root = manifest_dir().join("tests/it/costs");
    let (mut errors, mut leaves) = (Vec::new(), BTreeSet::new());
    check_contract_dir(&root, &root, 0, "costs", "contract", &mut errors, &mut leaves);
    assert!(leaves.len() >= 55, "expected >= 55 leaf cost contracts under costs/, found {}", leaves.len());
    assert!(errors.is_empty(), "costs/ hierarchy hygiene check failed:\n  - {}", errors.join("\n  - "));
}

#[test]
fn every_network_op_has_strict_costs_net_contract_and_no_orphans() {
    // 1. Compile-time SSOT: `layr_objects::cost::net_op::ALL` is generated by `layr-objects/build.rs`
    //    directly from `tests/it/costs_net/<group>/<op>.rs`, and `NetOp::from_ssot` is private so
    //    production code cannot compile an uncontracted network op. Verify `costs_net/` matches 1:1.
    let it_main = manifest_dir().join("tests/it/main.rs");
    let it_main_ast = syn::parse_file(&fs::read_to_string(&it_main).unwrap()).unwrap();
    let has_mod = it_main_ast
        .items
        .iter()
        .any(|item| matches!(item, Item::Mod(m) if m.ident == "costs_net" && m.content.is_none() && m.attrs.is_empty()));
    assert!(has_mod, "tests/it/main.rs must contain an attribute-free `mod costs_net;`");

    let root = manifest_dir().join("tests/it/costs_net");
    let (mut errors, mut covered) = (Vec::new(), BTreeSet::new());
    check_contract_dir(&root, &root, 0, "costs_net", "net_contract", &mut errors, &mut covered);
    assert!(errors.is_empty(), "costs_net/ hierarchy hygiene check failed:\n  - {}", errors.join("\n  - "));

    let generated: BTreeSet<String> = layr_objects::cost::net_op::ALL.iter().map(|op| op.as_str().to_string()).collect();
    assert_eq!(generated, covered, "build.rs generated net_op::ALL drifted from tests/it/costs_net/");

    // 2. Verify every generated `net_op::<group>::<OP>` is actually referenced in production code
    //    (no stale contracts), and enforce the audited gateway boundary across all cfg targets
    //    (including macOS/Windows code and `macro_rules!` bodies).
    const FORBIDDEN_MACRO_PATTERNS: &[&str] =
        &["disallowed_methods", "clippy::style", "clippy::all", "clippy::restriction", "allow(warnings", "expect(warnings"];
    const FORBIDDEN_RAW_CALLS: &[(&str, &str)] = &[
        ("Command", "new"),
        ("TcpStream", "connect"),
        ("TcpStream", "connect_timeout"),
        ("TcpSocket", "connect"),
        ("TcpSocket", "new_v4"),
        ("TcpSocket", "new_v6"),
        ("TcpSocket", "from_std_stream"),
        ("UdpSocket", "bind"),
        ("reqwest", "get"),
        ("libc", "socket"),
        ("libc", "connect"),
    ];
    const FORBIDDEN_MACRO_RAW_CALLS: &[&str] =
        &["Command::new", "TcpStream::connect", "TcpSocket::", "UdpSocket::bind", "reqwest::", "libc::socket", "libc::connect"];

    struct ProdNetAuditor {
        known: BTreeSet<String>,
        used: BTreeSet<String>,
        errors: Vec<String>,
        file: String,
        allow_gateway_expect: bool,
        allow_user_exec: bool,
    }
    impl ProdNetAuditor {
        fn check_macro_tokens(&mut self, tokens: &str) {
            let compact: String = tokens.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            for pat in FORBIDDEN_MACRO_PATTERNS {
                if compact.contains(pat) {
                    self.errors.push(format!("{}: forbidden lint suppression `{pat}` inside macro", self.file));
                }
            }
            if !self.allow_gateway_expect {
                for pat in FORBIDDEN_MACRO_RAW_CALLS {
                    if compact.contains(pat) {
                        self.errors.push(format!("{}: raw network/subprocess `{pat}` inside macro outside gateway", self.file));
                    }
                }
            }
            if !self.allow_user_exec && compact.contains("user_exec_cmd") {
                self.errors.push(format!("{}: `user_exec_cmd` inside macro outside audited user-exec modules", self.file));
            }
        }
    }
    impl<'ast> Visit<'ast> for ProdNetAuditor {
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
                let is_allow_or_expect = attr.path().is_ident("allow") || attr.path().is_ident("expect");
                let is_crate_test_attr = attr.path().is_ident("cfg_attr") && compact.starts_with("test,");
                if compact.contains("disallowed_methods") {
                    let is_gateway_expect = self.allow_gateway_expect && attr.path().is_ident("expect");
                    if !is_crate_test_attr && !is_gateway_expect {
                        self.errors.push(format!(
                            "{}: `clippy::disallowed_methods` may only be `#[expect(...)]` in audited gateway modules",
                            self.file
                        ));
                    }
                }
                if !is_crate_test_attr
                    && (compact.contains("clippy::style")
                        || compact.contains("clippy::all")
                        || compact.contains("clippy::restriction")
                        || (is_allow_or_expect && compact.split(',').any(|tok| tok == "warnings")))
                {
                    self.errors.push(format!(
                        "{}: broad lint suppression `{}` is forbidden (would bypass disallowed_methods)",
                        self.file, ml.tokens
                    ));
                }
            }
            visit::visit_attribute(self, attr);
        }
        fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
            if has_test_attr(&node.attrs) {
                return;
            }
            self.check_macro_tokens(&node.mac.tokens.to_string());
            visit::visit_item_macro(self, node);
        }
        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            self.check_macro_tokens(&node.tokens.to_string());
            visit::visit_macro(self, node);
        }
        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            let segs: Vec<String> = node.path.segments.iter().map(|s| s.ident.to_string()).collect();
            if segs.len() >= 2 {
                let tag = format!("{}/{}", segs[segs.len() - 2], segs[segs.len() - 1].to_ascii_lowercase());
                if self.known.contains(&tag) {
                    self.used.insert(tag);
                }
                if !self.allow_gateway_expect {
                    let pair = (segs[segs.len() - 2].as_str(), segs[segs.len() - 1].as_str());
                    if FORBIDDEN_RAW_CALLS.contains(&pair) || segs.iter().any(|s| s == "reqwest") {
                        self.errors.push(format!(
                            "{}: raw `{}` is forbidden outside audited gateway modules",
                            self.file,
                            segs.join("::")
                        ));
                    }
                }
            }
            if !self.allow_user_exec && segs.last().is_some_and(|s| s == "user_exec_cmd") {
                self.errors.push(format!("{}: `user_exec_cmd` is forbidden outside audited user-execution modules", self.file));
            }
            visit::visit_expr_path(self, node);
        }
    }

    const GATEWAY_FILES: &[&str] = &[
        "crates/layr-net/src/http_client.rs",
        "crates/layr-core/src/git.rs",
        "crates/layr-net/src/remote.rs",
        "crates/layr-objects/src/fsutil.rs",
    ];
    const USER_EXEC_FILES: &[&str] = &[
        "crates/layr-objects/src/fsutil.rs",
        "crates/layr-cli/src/main.rs",
        "crates/layr-cli/src/cc_daemon.rs",
        "crates/layr-cli/src/jobs.rs",
        "crates/layr-cli/src/cmd_release.rs",
        "crates/layr-cli/src/cmd_net/lifecycle.rs",
        "crates/layr-cli/src/host_vfs.rs",
        "crates/layr-cache/src/action_cache.rs",
        "crates/layr-cache/src/action_cache/seed.rs",
        "crates/layr-cache/src/adapters/mod.rs",
        "crates/layr-cache/src/cache_common.rs",
        "crates/layr-run/src/lib.rs",
        "crates/layr-run/src/sandbox.rs",
        "crates/layr-node/src/memo.rs",
    ];
    fn attr_path_str(attrs: &[Attribute]) -> Option<String> {
        attrs.iter().find_map(|a| {
            if a.path().is_ident("path")
                && let syn::Meta::NameValue(nv) = &a.meta
                && let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value
            {
                Some(s.value())
            } else {
                None
            }
        })
    }
    fn walk_prod_mods(file: &Path, mod_dir: &Path, items: &[Item], out: &mut BTreeSet<PathBuf>) {
        for item in items {
            if let Item::Mod(m) = item {
                if has_test_attr(&m.attrs) {
                    continue;
                }
                let name = m.ident.to_string();
                if let Some((_, sub_items)) = &m.content {
                    let sub_dir = attr_path_str(&m.attrs).map(|p| mod_dir.join(p)).unwrap_or_else(|| mod_dir.join(&name));
                    walk_prod_mods(file, &sub_dir, sub_items, out);
                } else {
                    let next = if let Some(rel) = attr_path_str(&m.attrs) {
                        let base = if mod_dir == file.parent().unwrap() { mod_dir } else { file.parent().unwrap() };
                        let p1 = base.join(&rel);
                        if p1.is_file() { p1 } else { mod_dir.join(&rel) }
                    } else {
                        let f1 = mod_dir.join(format!("{name}.rs"));
                        if f1.is_file() { f1 } else { mod_dir.join(&name).join("mod.rs") }
                    };
                    if next.is_file() {
                        collect_prod_file(&next, out);
                    }
                }
            }
        }
    }
    fn collect_prod_file(path: &Path, out: &mut BTreeSet<PathBuf>) {
        let canon = path.to_path_buf();
        if !out.insert(canon) {
            return;
        }
        let src = fs::read_to_string(path).unwrap();
        let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
        if has_test_attr(&parsed.attrs) {
            out.remove(path);
            return;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let parent = path.parent().unwrap();
        let mod_dir = if matches!(stem, "lib" | "main" | "mod") { parent.to_path_buf() } else { parent.join(stem) };
        walk_prod_mods(path, &mod_dir, &parsed.items, out);
    }

    let mut prod_files = BTreeSet::new();
    for entry in fs::read_dir(v2_crates_root()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "layr-testkit" {
            continue;
        }
        let src_dir = entry.path().join("src");
        for root in ["lib.rs", "main.rs"] {
            let p = src_dir.join(root);
            if p.is_file() {
                collect_prod_file(&p, &mut prod_files);
            }
        }
        let bin_dir = src_dir.join("bin");
        if bin_dir.is_dir() {
            for b in fs::read_dir(&bin_dir).unwrap().flatten() {
                let p = b.path();
                if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                    collect_prod_file(&p, &mut prod_files);
                } else if p.join("main.rs").is_file() {
                    collect_prod_file(&p.join("main.rs"), &mut prod_files);
                }
            }
        }
    }
    let mut auditor = ProdNetAuditor {
        known: generated.clone(),
        used: BTreeSet::new(),
        errors: Vec::new(),
        file: String::new(),
        allow_gateway_expect: false,
        allow_user_exec: false,
    };
    for path in prod_files {
        let norm = path.to_string_lossy().replace('\\', "/");
        if norm.ends_with("layr-objects/src/cost.rs") {
            continue;
        }
        let src = fs::read_to_string(&path).unwrap();
        if src.contains(concat!("ast-grep-", "ignore")) {
            auditor.errors.push(format!("{norm}: ast-grep ignore directive is forbidden"));
        }
        let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
        auditor.file = norm.clone();
        auditor.allow_gateway_expect = GATEWAY_FILES.iter().any(|g| norm.ends_with(g));
        auditor.allow_user_exec = USER_EXEC_FILES.iter().any(|g| norm.ends_with(g));
        auditor.visit_file(&parsed);
    }
    assert!(auditor.errors.is_empty(), "network gateway hygiene errors:\n  - {}", auditor.errors.join("\n  - "));
    let stale: Vec<_> = generated.difference(&auditor.used).collect();
    assert!(stale.is_empty(), "stale costs_net/ contract files with no production net_op reference: {stale:#?}");
}

#[test]
fn every_cost_counter_is_asserted_in_tests() {
    struct CostAssertionCollector {
        seen: BTreeSet<String>,
        all_names: BTreeSet<String>,
    }
    impl<'ast> Visit<'ast> for CostAssertionCollector {
        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            if let Some(last) = node.path.segments.last() {
                let id = last.ident.to_string();
                if self.all_names.contains(&id) && node.path.segments.iter().any(|s| s.ident == "Cost") {
                    self.seen.insert(id);
                }
            }
            visit::visit_expr_path(self, node);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            if mac.path.is_ident("assert_cost") || mac.path.is_ident("assert_scaling") {
                fn walk(mut cur: syn::buffer::Cursor<'_>, all: &BTreeSet<String>, seen: &mut BTreeSet<String>) {
                    while !cur.eof() {
                        if let Some((ident, next)) = cur.ident() {
                            let s = ident.to_string();
                            if all.contains(&s) {
                                seen.insert(s);
                            }
                            cur = next;
                        } else if let Some((inner, _, _, next)) = cur.any_group() {
                            walk(inner, all, seen);
                            cur = next;
                        } else if let Some((_, next)) = cur.token_tree() {
                            cur = next;
                        } else {
                            break;
                        }
                    }
                }
                let _ = syn::parse::Parser::parse2(
                    |input: syn::parse::ParseStream<'_>| {
                        input.step(|c| {
                            walk(*c, &self.all_names, &mut self.seen);
                            Ok(((), syn::buffer::Cursor::empty()))
                        })
                    },
                    mac.tokens.clone(),
                );
            }
            visit::visit_macro(self, mac);
        }
    }

    let all_names: BTreeSet<String> = Cost::ALL.iter().map(|c| format!("{c:?}")).collect();
    let mut files = Vec::new();
    collect_rs_files(&manifest_dir().join("tests/it/costs"), &mut files);
    collect_rs_files(&manifest_dir().join("tests/it/costs_net"), &mut files);
    collect_rs_files(&manifest_dir().join("tests/it/scenarios"), &mut files);
    files.push(v2_crates_root().join("layr-vfs-core/src/tree_cache.rs"));
    let mut collector = CostAssertionCollector { seen: BTreeSet::new(), all_names };
    for path in files {
        let src = fs::read_to_string(&path).unwrap();
        let parsed = syn::parse_file(&src).unwrap_or_else(|e| panic!("syn parse {}: {e}", path.display()));
        collector.visit_file(&parsed);
    }
    let missing: Vec<String> = Cost::ALL
        .iter()
        .filter(|&&c| c != Cost::CliInvocations)
        .map(|c| format!("{c:?}"))
        .filter(|v| !collector.seen.contains(v))
        .collect();
    assert!(
        missing.is_empty(),
        "Cost counters defined in layr-objects/src/cost.rs are never asserted in any cost test: {missing:?}"
    );
}

#[test]
fn cfg_predicate_classification_handles_nested_logic() {
    let cases = [
        ("#[cfg(test)] fn f() {}", true),
        ("#[cfg(test,)] fn f() {}", true),
        ("#[cfg(all(test, not(feature = \"x\")))] fn f() {}", true),
        ("#[cfg(all(test, not(feature = \"x\")),)] fn f() {}", true),
        ("#[cfg(all(not(feature = \"x\"), test))] fn f() {}", true),
        ("#[cfg(not(not(test)))] fn f() {}", true),
        ("#[cfg(any(test, all(test, unix)))] fn f() {}", true),
        ("#[cfg(any())] fn f() {}", true),
        ("#[cfg(any(test, unix))] fn f() {}", false),
        ("#[cfg(not(test))] fn f() {}", false),
        ("#[cfg(unix)] fn f() {}", false),
        ("#[cfg(all(unix, not(test)))] fn f() {}", false),
    ];
    for (src, expected_test_only) in cases {
        let file = syn::parse_file(src).unwrap_or_else(|e| panic!("parse `{src}`: {e}"));
        let Item::Fn(f) = &file.items[0] else { panic!("expected fn") };
        assert_eq!(has_test_attr(&f.attrs), expected_test_only, "misclassified `{src}`");
    }
}
