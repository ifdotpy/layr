//! AST-based production LOC and anti-duplication guards for Layr v2.
//!
//! Uses `syn` (real Rust parser) + `proc-macro2` span locations — no handwritten
//! lexers, no regexes, and no filename-based test guessing. Module reachability
//! is traced from crate roots following Rust's exact module-resolution rules,
//! with production reachability always taking precedence over `#[cfg(test)]`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprMethodCall, Field, FieldValue, FnArg, ForeignItem, ImplItem, Item, Lit, PathSegment, Stmt, TraitItem,
    UseRename, Variant,
};

const TEST_ONLY_CRATES: &[&str] = &["layr-testkit"];

const FILE_TOKEN_BUDGETS: &[(&str, usize)] = &[
    ("crates/layr-cache/src/adapters/mod.rs", 3_100),
    ("crates/layr-cache/src/adapters/registry.rs", 2_500),
    ("crates/layr-cache/src/adapters/cargo/mod.rs", 7_700),
    ("crates/layr-cache/src/adapters/node/mod.rs", 1_350),
    ("crates/layr-cache/src/adapters/ninja/mod.rs", 3_750),
    ("crates/layr-cache/src/adapters/exec/mod.rs", 500),
    ("crates/layr-cli/src/cc_daemon.rs", 3_250),
    ("crates/layr-cli/src/cmd_vcs.rs", 29_500),
    ("crates/layr-cli/src/main.rs", 9_200),
    ("crates/layr-cli/src/mcp.rs", 5_750),
    ("crates/layr-core/src/git_index.rs", 8_550),
    ("crates/layr-core/src/repo.rs", 55_000),
    ("crates/layr-core/src/repo_merge.rs", 12_700),
    ("crates/layr-net/src/http_client.rs", 4_050),
    ("crates/layr-net/src/protocol.rs", 22_000),
    ("crates/layr-net/src/remote.rs", 15_200),
    ("crates/layr-net/src/wire.rs", 3_200),
    ("crates/layr-net/src/negotiate.rs", 3_650),
    ("crates/layr-net/src/transfer.rs", 10_850),
    ("crates/layr-net/src/fetch_warm.rs", 1_700),
    ("crates/layr-objects/src/cdc.rs", 500),
    ("crates/layr-node/src/erofs.rs", 7_700),
];

<<<<<<< ours
const TOTAL_PROD_TOKEN_BUDGET: usize = 762_450;
||||||| base
const TOTAL_PROD_TOKEN_BUDGET: usize = 745_051;
=======
const TOTAL_PROD_TOKEN_BUDGET: usize = 747_750;
>>>>>>> theirs

fn unraw(ident: &syn::Ident) -> String {
    let s = ident.to_string();
    s.strip_prefix("r#").unwrap_or(&s).to_string()
}

fn is_test_attr(attr: &Attribute) -> bool {
    if attr.path().is_ident("test") {
        return true;
    }
    if !attr.path().is_ident("cfg") {
        return false;
    }
    fn check_meta(meta: syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
        if meta.path.is_ident("test") {
            return Ok(true);
        }
        if meta.path.is_ident("all") {
            let mut found = false;
            meta.parse_nested_meta(|nested| {
                if check_meta(nested)? {
                    found = true;
                }
                Ok(())
            })?;
            return Ok(found);
        }
        if meta.input.peek(syn::token::Paren) {
            let _content;
            syn::parenthesized!(_content in meta.input);
            let _: proc_macro2::TokenStream = _content.parse()?;
        } else if meta.input.peek(syn::Token![=]) {
            let _: syn::Expr = meta.value()?.parse()?;
        }
        Ok(false)
    }
    let mut matched = false;
    let _ = attr.parse_nested_meta(|meta| {
        if check_meta(meta)? {
            matched = true;
        }
        Ok(())
    });
    matched
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_test_attr)
}

fn explicit_mod_path(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if attr.path().is_ident("path")
            && let Ok(nv) = attr.meta.require_name_value()
            && let Expr::Lit(el) = &nv.value
            && let Lit::Str(s) = &el.lit
        {
            return Some(s.value());
        }
    }
    None
}

/// Base directory where Rust searches for external child `mod` files from `file_path`.
fn initial_mod_dir(file_path: &Path) -> PathBuf {
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = file_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if matches!(stem, "lib" | "main" | "mod") { parent.to_path_buf() } else { parent.join(stem) }
}

fn resolve_mod_file(search_dir: &Path, mod_name: &str, path_attr: Option<&str>) -> Option<PathBuf> {
    if let Some(rel) = path_attr {
        let p = search_dir.join(rel);
        return p.is_file().then(|| fs::canonicalize(&p).unwrap_or(p));
    }
    let direct = search_dir.join(format!("{mod_name}.rs"));
    if direct.is_file() {
        return Some(fs::canonicalize(&direct).unwrap_or(direct));
    }
    let nested = search_dir.join(mod_name).join("mod.rs");
    if nested.is_file() {
        return Some(fs::canonicalize(&nested).unwrap_or(nested));
    }
    None
}

/// Strip SQL `/* ... */` and `-- ...` comments, returning uppercase SQL word tokens and `.` tokens.
fn sql_tokens(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut toks = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            if !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
            }
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            if ch.is_ascii_alphanumeric() || ch == '_' {
                cur.push(ch.to_ascii_uppercase());
            } else {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
                if ch == '.' {
                    toks.push(".".to_string());
                }
            }
            i += ch.len_utf8();
        }
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    toks
}

/// Count every SQL `INSERT [OR <conflict>] INTO [schema.]<table>` or `REPLACE INTO [schema.]<table>`.
fn count_sql_writes(s: &str, table_upper: &str) -> usize {
    let toks = sql_tokens(s);
    let mut count = 0;
    let mut i = 0;
    while i < toks.len() {
        let target_idx = if toks[i] == "INSERT" {
            if i + 2 < toks.len() && toks[i + 1] == "INTO" {
                Some(i + 2)
            } else if i + 4 < toks.len() && toks[i + 1] == "OR" && toks[i + 3] == "INTO" {
                Some(i + 4)
            } else {
                None
            }
        } else if i + 2 < toks.len()
            && ((toks[i] == "REPLACE" && toks[i + 1] == "INTO") || (toks[i] == "DELETE" && toks[i + 1] == "FROM"))
        {
            Some(i + 2)
        } else {
            None
        };

        if let Some(mut ti) = target_idx {
            // Handle optional `schema . table` (including quoted `"main"."cache_entries"`).
            if ti + 2 < toks.len() && toks[ti + 1] == "." {
                ti += 2;
            }
            if toks[ti] == table_upper {
                count += 1;
                i = ti + 1;
                continue;
            }
        }
        i += 1;
    }
    count
}

fn eval_concat_args(tokens: proc_macro2::TokenStream) -> Option<String> {
    let parser = syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated;
    let args = syn::parse::Parser::parse2(parser, tokens).ok()?;
    let mut out = String::new();
    for arg in args {
        match arg {
            Expr::Lit(el) => match el.lit {
                Lit::Str(s) => out.push_str(&s.value()),
                Lit::Char(c) => out.push(c.value()),
                _ => return None,
            },
            Expr::Macro(em) if em.mac.path.is_ident("concat") => {
                out.push_str(&eval_concat_args(em.mac.tokens)?);
            }
            Expr::Macro(em) if em.mac.path.is_ident("stringify") => {
                out.push_str(&em.mac.tokens.to_string());
            }
            _ => return None,
        }
    }
    Some(out)
}

fn mac_name(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| unraw(&s.ident))
}

fn has_cfg_attr_path(attrs: &[Attribute]) -> bool {
    fn tokens_have_path_eq(tokens: proc_macro2::TokenStream) -> bool {
        let mut iter = tokens.into_iter().peekable();
        while let Some(tt) = iter.next() {
            match tt {
                proc_macro2::TokenTree::Group(g) => {
                    if tokens_have_path_eq(g.stream()) {
                        return true;
                    }
                }
                proc_macro2::TokenTree::Ident(id) if unraw(&id) == "path" => {
                    if matches!(iter.peek(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '=') {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
    attrs.iter().any(|attr| {
        attr.path().segments.last().is_some_and(|s| unraw(&s.ident) == "cfg_attr")
            && matches!(&attr.meta, syn::Meta::List(ml) if tokens_have_path_eq(ml.tokens.clone()))
    })
}

#[derive(Default)]
struct FileAudit {
    #[cfg_attr(not(test), allow(dead_code))]
    prod_lines: usize,
    prod_tokens: usize,
    prod_child_mods: Vec<PathBuf>,
    test_child_mods: Vec<PathBuf>,
    violations: Vec<String>,
    auth_req_refs: usize,
    insert_layers: usize,
    insert_cache_entries: usize,
    erofs_magic_refs: usize,
}

fn is_doc_attr_group(group: &proc_macro2::Group) -> bool {
    if group.delimiter() != proc_macro2::Delimiter::Bracket {
        return false;
    }
    let mut it = group.stream().into_iter();
    matches!(it.next(), Some(proc_macro2::TokenTree::Ident(id)) if id == "doc")
        && matches!(it.next(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '=')
}

fn is_pos_excluded(excluded: &BTreeMap<usize, Vec<(usize, usize)>>, span: proc_macro2::Span) -> bool {
    let start = span.start();
    excluded.get(&start.line).is_some_and(|ranges| ranges.iter().any(|&(s, e)| start.column >= s && start.column < e))
}

/// Count production Rust tokens excluding `#[cfg(test)]` / `#[test]` spans, doc comments
/// (`#[doc = ...]`), and commas (`,`) so formatting (`rustfmt`), line-wrapping, and comments
/// never affect size budgets.
fn count_prod_tokens(stream: proc_macro2::TokenStream, excluded: &BTreeMap<usize, Vec<(usize, usize)>>) -> usize {
    let mut total = 0usize;
    let mut iter = stream.into_iter().peekable();
    while let Some(tt) = iter.next() {
        if let proc_macro2::TokenTree::Punct(ref p) = tt
            && p.as_char() == '#'
        {
            let mut look = iter.clone();
            let has_bang = matches!(look.peek(), Some(proc_macro2::TokenTree::Punct(b)) if b.as_char() == '!');
            if has_bang {
                look.next();
            }
            if let Some(proc_macro2::TokenTree::Group(g)) = look.next()
                && is_doc_attr_group(&g)
            {
                if has_bang {
                    iter.next();
                }
                iter.next();
                continue;
            }
        }
        if is_pos_excluded(excluded, tt.span()) {
            continue;
        }
        match tt {
            proc_macro2::TokenTree::Group(g) => total += 2 + count_prod_tokens(g.stream(), excluded),
            proc_macro2::TokenTree::Punct(p) if p.as_char() == ',' => {}
            _ => total += 1,
        }
    }
    total
}

struct AstAuditor<'a> {
    lines: Vec<&'a str>,
    file_path: &'a Path,
    file_dir: PathBuf,
    mod_dir_stack: Vec<PathBuf>,
    /// Per 1-based line, excluded `[start_col, end_col)` character intervals (`usize::MAX` = EOL).
    excluded_ranges: BTreeMap<usize, Vec<(usize, usize)>>,
    prod_child_mods: Vec<PathBuf>,
    test_child_mods: Vec<PathBuf>,
    violations: Vec<String>,
    auth_req_refs: usize,
    insert_layers: usize,
    insert_cache_entries: usize,
    erofs_magic_refs: usize,
}

impl<'a> AstAuditor<'a> {
    fn current_mod_dir(&self) -> &Path {
        self.mod_dir_stack.last().expect("mod_dir_stack non-empty")
    }

    /// In Rust, a top-level `#[path = "..."]` in a non-`mod.rs` file (`a.rs`) resolves
    /// relative to the directory containing `a.rs`, whereas unattributed `mod b;` resolves
    /// relative to `a/`. Inside an inline `mod`, both resolve relative to the inline mod dir.
    fn mod_base_dir(&self, has_path_attr: bool) -> &Path {
        if has_path_attr && self.mod_dir_stack.len() == 1 { &self.file_dir } else { self.current_mod_dir() }
    }

    fn exclude_span(&mut self, attrs: &[Attribute], node_span: proc_macro2::Span) {
        let start = attrs
            .first()
            .map(|a| a.span().start())
            .filter(|a| (a.line, a.column) < (node_span.start().line, node_span.start().column))
            .unwrap_or_else(|| node_span.start());
        let end = node_span.end();

        if start.line == end.line {
            self.excluded_ranges.entry(start.line).or_default().push((start.column, end.column));
            return;
        }
        self.excluded_ranges.entry(start.line).or_default().push((start.column, usize::MAX));
        for ln in (start.line + 1)..end.line {
            self.excluded_ranges.entry(ln).or_default().push((0, usize::MAX));
        }
        self.excluded_ranges.entry(end.line).or_default().push((0, end.column));
    }

    fn count_excluded_lines(&self) -> usize {
        let mut excluded = 0usize;
        for (&line_no, ranges) in &self.excluded_ranges {
            let Some(&line_str) = self.lines.get(line_no.saturating_sub(1)) else {
                continue;
            };
            let chars: Vec<char> = line_str.chars().collect();
            let mut sorted = ranges.clone();
            sorted.sort_unstable();
            let mut merged: Vec<(usize, usize)> = Vec::new();
            for (s, e) in sorted {
                let s = s.min(chars.len());
                let e = e.min(chars.len());
                if let Some(last) = merged.last_mut()
                    && s <= last.1
                {
                    last.1 = last.1.max(e);
                } else {
                    merged.push((s, e));
                }
            }
            // Check every uncovered gap on this line: if only whitespace / `,` / `;` / trailing `//`, line is test-only.
            let mut pos = 0usize;
            let mut has_prod_code = false;
            for (s, e) in &merged {
                if pos < *s {
                    let gap: String = chars[pos..*s].iter().collect();
                    let trimmed = gap.trim_matches(|c: char| c.is_whitespace() || c == ',' || c == ';');
                    if !trimmed.is_empty() {
                        has_prod_code = true;
                        break;
                    }
                }
                pos = *e;
            }
            if !has_prod_code && pos < chars.len() {
                let tail: String = chars[pos..].iter().collect();
                let trimmed = tail.trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == ';');
                if !trimmed.is_empty() && !trimmed.starts_with("//") {
                    has_prod_code = true;
                }
            }
            if !has_prod_code {
                excluded += 1;
            }
        }
        excluded
    }

    fn check_sql_str(&mut self, s: &str) {
        self.insert_layers += count_sql_writes(s, "LAYERS");
        self.insert_cache_entries += count_sql_writes(s, "CACHE_ENTRIES");
    }

    fn scan_macro_tokens(&mut self, mac_path: &syn::Path, tokens: proc_macro2::TokenStream) {
        let mname = mac_name(mac_path).unwrap_or_default();
        if mname == "stringify" {
            return;
        }
        if mname == "include" {
            let norm_path = self.file_path.to_string_lossy().replace('\\', "/");
            let is_ssot_net_ops = norm_path.ends_with("crates/layr-objects/src/cost.rs")
                && tokens.to_string().replace(' ', "") == r#"concat!(env!("OUT_DIR"),"/net_ops.rs")"#;
            if !is_ssot_net_ops {
                self.violations.push(format!(
                    "{}: `include!()` is forbidden in v2 prod code (bypasses LOC/AST audit)",
                    self.file_path.display()
                ));
            }
            return;
        }
        if mname == "include_str" {
            let resolved = syn::parse2::<syn::LitStr>(tokens.clone()).map(|ls| ls.value()).ok().or_else(|| {
                // Also handle `include_str!(concat!("a", "b"))`
                syn::parse2::<Expr>(tokens.clone()).ok().and_then(|e| match e {
                    Expr::Macro(em) if mac_name(&em.mac.path).as_deref() == Some("concat") => eval_concat_args(em.mac.tokens),
                    _ => None,
                })
            });
            match resolved {
                Some(rel) => {
                    let target = self.file_dir.join(rel);
                    if let Ok(text) = fs::read_to_string(&target) {
                        self.check_sql_str(&text);
                    }
                }
                None => self
                    .violations
                    .push(format!("{}: non-literal `include_str!()` cannot be statically audited", self.file_path.display())),
            }
            return;
        }
        if mname == "concat"
            && let Some(joined) = eval_concat_args(tokens.clone())
        {
            self.check_sql_str(&joined);
            return;
        }
        let mut iter = tokens.into_iter().peekable();
        while let Some(tt) = iter.next() {
            match tt {
                proc_macro2::TokenTree::Group(g) => {
                    self.scan_macro_tokens(mac_path, g.stream());
                }
                proc_macro2::TokenTree::Ident(id) => {
                    let name = unraw(&id);
                    // Detect nested `concat!(...)`, `stringify!(...)`, `include!(...)` inside outer macros.
                    if matches!(name.as_str(), "concat" | "stringify" | "include")
                        && matches!(iter.peek(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '!')
                    {
                        iter.next(); // consume '!'
                        if let Some(proc_macro2::TokenTree::Group(g)) = iter.next() {
                            if name == "include" {
                                self.violations.push(format!(
                                    "{}: nested `include!()` is forbidden in v2 prod code",
                                    self.file_path.display()
                                ));
                            } else if name == "concat" {
                                if let Some(joined) = eval_concat_args(g.stream()) {
                                    self.check_sql_str(&joined);
                                } else {
                                    self.scan_macro_tokens(mac_path, g.stream());
                                }
                            }
                            continue;
                        }
                    }
                    // Fail closed if a macro defines an out-of-line `mod foo;` or `mod $name;`.
                    if name == "mod" {
                        let is_dollar_ident = matches!(iter.peek(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == '$');
                        if is_dollar_ident {
                            iter.next(); // consume '$'
                        }
                        if let Some(proc_macro2::TokenTree::Ident(mod_id)) = iter.peek().cloned() {
                            iter.next();
                            if matches!(iter.peek(), Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ';') {
                                self.violations.push(format!(
                                    "{}: macro-generated out-of-line `mod {}{}` is forbidden in v2 prod code",
                                    self.file_path.display(),
                                    if is_dollar_ident { "$" } else { "" },
                                    mod_id
                                ));
                            }
                        }
                        continue;
                    }
                    if name == "authenticate_request" {
                        self.auth_req_refs += 1;
                    } else if name == "EROFS_SUPER_MAGIC_V1" {
                        self.erofs_magic_refs += 1;
                    }
                }
                proc_macro2::TokenTree::Literal(lit) => {
                    let ts: proc_macro2::TokenStream = proc_macro2::TokenTree::Literal(lit).into();
                    if let Ok(ls) = syn::parse2::<syn::LitStr>(ts.clone()) {
                        self.check_sql_str(&ls.value());
                    } else if let Ok(lbs) = syn::parse2::<syn::LitByteStr>(ts.clone()) {
                        if let Ok(s) = std::str::from_utf8(&lbs.value()) {
                            self.check_sql_str(s);
                        }
                    } else if let Ok(lcs) = syn::parse2::<syn::LitCStr>(ts)
                        && let Ok(s) = lcs.value().to_str()
                    {
                        self.check_sql_str(s);
                    }
                }
                proc_macro2::TokenTree::Punct(_) => {}
            }
        }
    }

    fn collect_test_child_mods_recursive(&mut self, dir: &Path, items: &[Item]) {
        for item in items {
            if let Item::Mod(m) = item {
                let name = unraw(&m.ident);
                let path_attr = explicit_mod_path(&m.attrs);
                if let Some((_, sub_items)) = &m.content {
                    let sub_dir = path_attr.map(|rel| dir.join(rel)).unwrap_or_else(|| dir.join(&name));
                    self.collect_test_child_mods_recursive(&sub_dir, sub_items);
                } else if let Some(child) = resolve_mod_file(dir, &name, path_attr.as_deref()) {
                    self.test_child_mods.push(child);
                }
            }
        }
    }
}

macro_rules! visit_subitem_with_macro {
    ($method:ident, $ty:ident, $($arm:ident),+ $(,)?) => {
        fn $method(&mut self, item: &'ast $ty) {
            let attrs: &[Attribute] = match item {
                $($ty::$arm(i) => &i.attrs,)+
                _ => &[],
            };
            if has_test_attr(attrs) {
                self.exclude_span(attrs, item.span());
                return;
            }
            if let $ty::Macro(m) = item {
                self.scan_macro_tokens(&m.mac.path, m.mac.tokens.clone());
                return;
            }
            visit::$method(self, item);
        }
    };
}

macro_rules! visit_attr_node {
    ($($method:ident => $ty:ty),+ $(,)?) => {
        $(
            fn $method(&mut self, node: &'ast $ty) {
                if has_test_attr(&node.attrs) {
                    self.exclude_span(&node.attrs, node.span());
                    return;
                }
                visit::$method(self, node);
            }
        )+
    };
}

impl<'ast> Visit<'ast> for AstAuditor<'_> {
    fn visit_attribute(&mut self, _attr: &'ast Attribute) {
        // Never scan doc comments (`#[doc = "..."]`) or attributes for SQL/ident duplication.
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs: &[Attribute] = match item {
            Item::Const(i) => &i.attrs,
            Item::Enum(i) => &i.attrs,
            Item::ExternCrate(i) => &i.attrs,
            Item::Fn(i) => &i.attrs,
            Item::ForeignMod(i) => &i.attrs,
            Item::Impl(i) => &i.attrs,
            Item::Macro(i) => &i.attrs,
            Item::Mod(i) => &i.attrs,
            Item::Static(i) => &i.attrs,
            Item::Struct(i) => &i.attrs,
            Item::Trait(i) => &i.attrs,
            Item::TraitAlias(i) => &i.attrs,
            Item::Type(i) => &i.attrs,
            Item::Union(i) => &i.attrs,
            Item::Use(i) => &i.attrs,
            _ => &[],
        };

        if let Item::Mod(m) = item {
            let name = unraw(&m.ident);
            if has_cfg_attr_path(&m.attrs) {
                self.violations.push(format!(
                    "{}: `#[cfg_attr(..., path = ...)]` on `mod {name}` is forbidden in v2",
                    self.file_path.display()
                ));
            }
            let path_attr = explicit_mod_path(&m.attrs);
            let base_dir = self.mod_base_dir(path_attr.is_some()).to_path_buf();
            let is_test = has_test_attr(&m.attrs);
            if let Some((_, sub_items)) = &m.content {
                let sub_dir = path_attr.map(|rel| base_dir.join(rel)).unwrap_or_else(|| base_dir.join(&name));
                if is_test {
                    self.collect_test_child_mods_recursive(&sub_dir, sub_items);
                    self.exclude_span(attrs, item.span());
                    return;
                }
                self.mod_dir_stack.push(sub_dir);
                for sub in sub_items {
                    self.visit_item(sub);
                }
                self.mod_dir_stack.pop();
                return;
            } else {
                if let Some(child) = resolve_mod_file(&base_dir, &name, path_attr.as_deref()) {
                    if !is_test && child.extension().and_then(|e| e.to_str()) != Some("rs") {
                        self.violations.push(format!(
                            "{}: prod `mod {name}` resolves to non-.rs file {}",
                            self.file_path.display(),
                            child.display()
                        ));
                    }
                    if is_test {
                        self.test_child_mods.push(child);
                    } else {
                        self.prod_child_mods.push(child);
                    }
                }
                if is_test {
                    self.exclude_span(attrs, item.span());
                }
                return;
            }
        }

        if has_test_attr(attrs) {
            self.exclude_span(attrs, item.span());
            return;
        }
        if let Item::Const(c) = item
            && unraw(&c.ident) == "EROFS_SUPER_MAGIC_V1"
        {
            self.erofs_magic_refs += 1;
        }
        if let Item::Macro(im) = item {
            self.scan_macro_tokens(&im.mac.path, im.mac.tokens.clone());
            return;
        }
        visit::visit_item(self, item);
    }

    visit_subitem_with_macro!(visit_impl_item, ImplItem, Const, Fn, Type, Macro);
    visit_subitem_with_macro!(visit_trait_item, TraitItem, Const, Fn, Type, Macro);
    visit_subitem_with_macro!(visit_foreign_item, ForeignItem, Fn, Static, Type, Macro);
    visit_attr_node!(
        visit_field => Field,
        visit_variant => Variant,
        visit_arm => syn::Arm,
        visit_field_value => FieldValue,
    );

    fn visit_fn_arg(&mut self, arg: &'ast FnArg) {
        let attrs: &[Attribute] = match arg {
            FnArg::Receiver(r) => &r.attrs,
            FnArg::Typed(t) => &t.attrs,
        };
        if has_test_attr(attrs) {
            self.exclude_span(attrs, arg.span());
            return;
        }
        visit::visit_fn_arg(self, arg);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        let attrs: &[Attribute] = match stmt {
            Stmt::Local(l) => &l.attrs,
            Stmt::Macro(m) => &m.attrs,
            Stmt::Expr(e, _) => expr_attrs(e),
            Stmt::Item(_) => &[],
        };
        if has_test_attr(attrs) {
            self.exclude_span(attrs, stmt.span());
            return;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_stmt_macro(&mut self, sm: &'ast syn::StmtMacro) {
        self.scan_macro_tokens(&sm.mac.path, sm.mac.tokens.clone());
    }

    fn visit_use_rename(&mut self, ur: &'ast UseRename) {
        let name = unraw(&ur.ident);
        if name == "authenticate_request" {
            self.auth_req_refs += 1;
        } else if name == "EROFS_SUPER_MAGIC_V1" {
            self.erofs_magic_refs += 1;
        }
        visit::visit_use_rename(self, ur);
    }

    fn visit_expr_method_call(&mut self, mc: &'ast ExprMethodCall) {
        if unraw(&mc.method) == "authenticate_request" {
            self.auth_req_refs += 1;
        }
        visit::visit_expr_method_call(self, mc);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let attrs = expr_attrs(expr);
        if has_test_attr(attrs) {
            self.exclude_span(attrs, expr.span());
            return;
        }
        if let Expr::Path(ep) = expr
            && ep.path.segments.last().is_some_and(|s| unraw(&s.ident) == "authenticate_request")
        {
            self.auth_req_refs += 1;
        }
        if let Expr::Macro(em) = expr {
            self.scan_macro_tokens(&em.mac.path, em.mac.tokens.clone());
            return;
        }
        visit::visit_expr(self, expr);
    }

    fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
        self.check_sql_str(&lit.value());
        visit::visit_lit_str(self, lit);
    }

    fn visit_lit_byte_str(&mut self, lit: &'ast syn::LitByteStr) {
        if let Ok(s) = std::str::from_utf8(&lit.value()) {
            self.check_sql_str(s);
        }
        visit::visit_lit_byte_str(self, lit);
    }

    fn visit_lit_cstr(&mut self, lit: &'ast syn::LitCStr) {
        if let Ok(s) = lit.value().to_str() {
            self.check_sql_str(s);
        }
        visit::visit_lit_cstr(self, lit);
    }

    fn visit_path_segment(&mut self, seg: &'ast PathSegment) {
        if unraw(&seg.ident) == "EROFS_SUPER_MAGIC_V1" {
            self.erofs_magic_refs += 1;
        }
        visit::visit_path_segment(self, seg);
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Array(e) => &e.attrs,
        Expr::Assign(e) => &e.attrs,
        Expr::Async(e) => &e.attrs,
        Expr::Await(e) => &e.attrs,
        Expr::Binary(e) => &e.attrs,
        Expr::Block(e) => &e.attrs,
        Expr::Break(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::Cast(e) => &e.attrs,
        Expr::Closure(e) => &e.attrs,
        Expr::Const(e) => &e.attrs,
        Expr::Continue(e) => &e.attrs,
        Expr::Field(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::Group(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Index(e) => &e.attrs,
        Expr::Let(e) => &e.attrs,
        Expr::Lit(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Paren(e) => &e.attrs,
        Expr::Path(e) => &e.attrs,
        Expr::Range(e) => &e.attrs,
        Expr::RawAddr(e) => &e.attrs,
        Expr::Reference(e) => &e.attrs,
        Expr::Repeat(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Struct(e) => &e.attrs,
        Expr::Try(e) => &e.attrs,
        Expr::TryBlock(e) => &e.attrs,
        Expr::Tuple(e) => &e.attrs,
        Expr::Unary(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

fn audit_source(file_path: &Path, src: &str) -> FileAudit {
    let file = syn::parse_file(src).unwrap_or_else(|e| panic!("failed to parse Rust file {}: {e}", file_path.display()));
    let lines: Vec<&str> = src.split('\n').collect();
    let total_lines = if src.is_empty() {
        0
    } else if src.ends_with('\n') {
        lines.len() - 1
    } else {
        lines.len()
    };

    let file_dir = file_path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let mut auditor = AstAuditor {
        lines,
        file_path,
        file_dir: file_dir.clone(),
        mod_dir_stack: vec![initial_mod_dir(file_path)],
        excluded_ranges: BTreeMap::new(),
        prod_child_mods: Vec::new(),
        test_child_mods: Vec::new(),
        violations: Vec::new(),
        auth_req_refs: 0,
        insert_layers: 0,
        insert_cache_entries: 0,
        erofs_magic_refs: 0,
    };

    if has_test_attr(&file.attrs) {
        let dir = initial_mod_dir(file_path);
        auditor.collect_test_child_mods_recursive(&dir, &file.items);
        return FileAudit { prod_lines: 0, prod_tokens: 0, test_child_mods: auditor.test_child_mods, ..Default::default() };
    }

    auditor.visit_file(&file);
    let stream: proc_macro2::TokenStream =
        src.parse().unwrap_or_else(|e| panic!("failed to lex Rust file {}: {e}", file_path.display()));
    let prod_tokens = count_prod_tokens(stream, &auditor.excluded_ranges);
    FileAudit {
        prod_lines: total_lines.saturating_sub(auditor.count_excluded_lines()),
        prod_tokens,
        prod_child_mods: auditor.prod_child_mods,
        test_child_mods: auditor.test_child_mods,
        violations: auditor.violations,
        auth_req_refs: auditor.auth_req_refs,
        insert_layers: auditor.insert_layers,
        insert_cache_entries: auditor.insert_cache_entries,
        erofs_magic_refs: auditor.erofs_magic_refs,
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(fs::canonicalize(&p).unwrap_or(p));
        }
    }
}

fn crate_roots(src_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for name in ["lib.rs", "main.rs"] {
        let p = src_dir.join(name);
        if p.is_file() {
            roots.push(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    let bin_dir = src_dir.join("bin");
    if bin_dir.is_dir() {
        collect_rs_files(&bin_dir, &mut roots);
    }
    roots
}

/// Classify test-only files using Rust reachability: production reachability from
/// crate roots ALWAYS takes precedence over any `#[cfg(test)]` reference.
fn classify_test_only_files(roots: &[PathBuf], audits: &BTreeMap<PathBuf, FileAudit>) -> BTreeSet<PathBuf> {
    let mut prod_reachable: BTreeSet<PathBuf> = BTreeSet::new();
    let mut prod_queue: Vec<PathBuf> = roots.to_vec();
    while let Some(f) = prod_queue.pop() {
        if !prod_reachable.insert(f.clone()) {
            continue;
        }
        if let Some(a) = audits.get(&f) {
            for child in &a.prod_child_mods {
                if !prod_reachable.contains(child) {
                    prod_queue.push(child.clone());
                }
            }
        }
    }

    let mut test_only: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_queue: Vec<PathBuf> = Vec::new();
    for f in &prod_reachable {
        if let Some(a) = audits.get(f) {
            for child in &a.test_child_mods {
                if !prod_reachable.contains(child) {
                    test_queue.push(child.clone());
                }
            }
        }
    }
    while let Some(f) = test_queue.pop() {
        if prod_reachable.contains(&f) || !test_only.insert(f.clone()) {
            continue;
        }
        if let Some(a) = audits.get(&f) {
            for child in a.prod_child_mods.iter().chain(a.test_child_mods.iter()) {
                if !prod_reachable.contains(child) && !test_only.contains(child) {
                    test_queue.push(child.clone());
                }
            }
        }
    }
    test_only
}

fn repo_root() -> PathBuf {
    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let p = manifest_dir.parent().and_then(Path::parent).expect("repo root").to_path_buf();
    fs::canonicalize(&p).unwrap_or(p)
}

fn posix_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

#[test]
fn v2_prod_loc_and_duplication_budgets() {
    let root = repo_root();
    let crates_dir = root.join("crates");
    let mut files = Vec::new();
    let mut all_roots = Vec::new();
    for entry in fs::read_dir(&crates_dir).expect("read crates").flatten() {
        let crate_name = entry.file_name().to_string_lossy().into_owned();
        if TEST_ONLY_CRATES.contains(&crate_name.as_str()) {
            continue;
        }
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            all_roots.extend(crate_roots(&src_dir));
            collect_rs_files(&src_dir, &mut files);
        }
    }
    files.sort();

    let mut audits: BTreeMap<PathBuf, FileAudit> = BTreeMap::new();
    for path in &files {
        let src = fs::read_to_string(path).expect("read rs file");
        audits.insert(path.clone(), audit_source(path, &src));
    }

    let test_only_files = classify_test_only_files(&all_roots, &audits);

    let budgets: BTreeMap<&str, usize> = FILE_TOKEN_BUDGETS.iter().copied().collect();
    let mut seen_budget_files: BTreeSet<String> = BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();
    fn check_max(errors: &mut Vec<String>, label: &str, count: usize, limit: usize) {
        eprintln!("    {label}: {count} (<= {limit})");
        if count > limit {
            errors.push(format!("{label}: {count} > {limit}"));
        }
    }

    let mut total_prod_tokens = 0usize;
    let mut cli_insert_cache_entries = 0usize;

    for (path, audit) in &audits {
        if test_only_files.contains(path) {
            continue;
        }
        for v in &audit.violations {
            errors.push(v.clone());
        }
        for child in &audit.prod_child_mods {
            if !audits.contains_key(child) {
                errors.push(format!(
                    "{}: prod child module outside crates/*/src/*.rs: {}",
                    posix_rel(&root, path),
                    child.display()
                ));
            }
        }
        let rel = posix_rel(&root, path);
        total_prod_tokens += audit.prod_tokens;

        if let Some(&limit) = budgets.get(rel.as_str()) {
            seen_budget_files.insert(rel.clone());
            check_max(&mut errors, &format!("prod tokens {rel}"), audit.prod_tokens, limit);
        }
        if rel == "crates/layr-net/src/protocol.rs" {
            check_max(&mut errors, "protocol.rs authenticate_request refs", audit.auth_req_refs, 1);
        }
        if rel == "crates/layr-core/src/repo.rs" {
            check_max(&mut errors, "repo.rs INSERT INTO layers", audit.insert_layers, 3);
        }
        if rel == "crates/layr-node/src/erofs.rs" {
            check_max(&mut errors, "erofs.rs EROFS_SUPER_MAGIC_V1 refs", audit.erofs_magic_refs, 3);
        }
        if rel.starts_with("crates/layr-cli/src/") {
            cli_insert_cache_entries += audit.insert_cache_entries;
        }
    }

    check_max(&mut errors, "layr-cli INSERT/REPLACE/DELETE cache_entries", cli_insert_cache_entries, 0);
    check_max(&mut errors, "total v2 prod tokens", total_prod_tokens, TOTAL_PROD_TOKEN_BUDGET);
    for &b in budgets.keys() {
        if !seen_budget_files.contains(b) {
            errors.push(format!("budgeted file missing: {b}"));
        }
    }

    assert!(errors.is_empty(), "v2 token / anti-duplication guard failed:\n  {}", errors.join("\n  "));
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn prod(src: &str) -> usize {
        audit_source(Path::new("dummy.rs"), src).prod_lines
    }

    #[test]
    fn prod_tokens_are_format_and_comment_invariant() {
        let compact = "pub fn f(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t { fn x() {} }\n";
        let formatted = "/// Helpful doc comment\n/// spanning two lines.\npub fn f(\n    a: i32,\n    b: i32,\n) -> i32 {\n    // inline comment\n    a + b\n}\n#[cfg(test)]\nmod t {\n    fn x() {}\n}\n";
        let a = audit_source(Path::new("dummy.rs"), compact);
        let b = audit_source(Path::new("dummy.rs"), formatted);
        assert_eq!(a.prod_tokens, b.prod_tokens, "prod token count must be identical across rustfmt and doc/comment edits");
        assert!(a.prod_tokens > 0);
    }

    #[test]
    fn early_cfg_test_mod_does_not_hide_prod() {
        let src = "use std::fs;\n#[cfg(test)]\nmod cargo_tests;\n\npub fn real() -> usize {\n    42\n}\n";
        assert_eq!(prod(src), 5);
    }

    #[test]
    fn prod_after_cfg_test_block_is_counted() {
        let src = "pub fn a() {}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\npub struct After {\n    x: i32,\n}\n";
        assert_eq!(prod(src), 4);
    }

    #[test]
    fn cfg_test_const_fn_does_not_swallow_following_prod() {
        let src = "#[cfg(test)]\nconst fn helper() -> u8 {\n    1\n}\npub fn real() -> u8 {\n    2\n}\n";
        assert_eq!(prod(src), 3);
    }

    #[test]
    fn cfg_test_field_variant_param_arm_struct_expr_do_not_run_away() {
        assert_eq!(prod("pub struct S {\n    #[cfg(test)]\n    a: u8,\n    b: u8,\n}\npub fn after() {}\n"), 4);
        assert_eq!(prod("pub enum E {\n    #[cfg(test)]\n    A,\n    B,\n}\npub fn after() {}\n"), 4);
        assert_eq!(prod("pub fn f(#[cfg(test)] a: u8, b: u8) {}\npub fn after() {}\n"), 2);
        assert_eq!(
            prod("pub fn f(x: u8) -> u8 {\n    match x {\n        #[cfg(test)]\n        0 => 1,\n        _ => 2,\n    }\n}\n"),
            5
        );
        assert_eq!(prod("pub fn f() -> S {\n    S {\n        #[cfg(test)]\n        a: 1,\n        b: 2,\n    }\n}\n"), 5);
    }

    #[test]
    fn stringify_and_doc_comments_do_not_corrupt_counts() {
        let src = "/// INSERT INTO cache_entries and INSERT INTO layers\nconst S: &str = stringify!(#![cfg(test)] authenticate_request);\npub fn real() {}\n";
        let a = audit_source(Path::new("dummy.rs"), src);
        assert_eq!(a.prod_lines, 3);
        assert_eq!(a.insert_cache_entries, 0);
        assert_eq!(a.insert_layers, 0);
        assert_eq!(a.auth_req_refs, 0);
    }

    #[test]
    fn nested_inner_cfg_test_and_standalone_test_fn_excluded() {
        let src = "pub fn a() {}\nmod tests {\n    #![cfg(test)]\n    fn t() {}\n}\n#[test]\nfn standalone() {}\npub fn b() {}\n";
        assert_eq!(prod(src), 2);
    }

    #[test]
    fn mixed_and_dual_test_items_on_same_line() {
        assert_eq!(prod("#[cfg(test)] fn t() {} pub fn prod() {}\n"), 1);
        assert_eq!(prod("#[cfg(test)] fn a() {} #[cfg(test)] fn b() {}\n"), 0);
    }

    #[test]
    fn cfg_not_test_and_any_remain_prod() {
        let src = "#[cfg(not(test))]\npub fn a() {}\n#[cfg(any(test, feature = \"x\"))]\npub fn b() {}\n";
        assert_eq!(prod(src), 4);
    }

    #[test]
    fn cfg_test_if_else_excludes_entire_branch() {
        let src = "pub fn f(c: bool) {\n    #[cfg(test)]\n    if c {\n        let _ = 1;\n    } else {\n        let _ = 2;\n    }\n    let _ = 3;\n}\n";
        assert_eq!(prod(src), 3);
    }

    #[test]
    fn duplication_checks_catch_obfuscations_and_respect_word_boundaries() {
        let src = r#"
            /// INSERT INTO cache_entries
            #[cfg(test)]
            mod t {
                fn f() {
                    let _ = "INSERT INTO layers";
                    authenticate_request(1);
                }
            }
            macro_rules! q { () => { "INSERT OR IGNORE INTO layers; INSERT INTO main.layers" } }
            pub fn prod() {
                let _ = "INSERT INTO cache_entries_backup";
                let _ = "INSERT /* c */ INTO layers";
                let _ = "INSERT INTO \"main\".\"cache_entries\" VALUES (1)";
                let _ = "INSERT INTO main . \"cache_entries\" VALUES (2)";
                let _ = "REPLACE INTO cache_entries";
                let _ = format!(concat!("INSERT ", "INTO ", stringify!(cache_entries)));
                let _ = b"INSERT INTO cache_entries";
                let _ = r#authenticate_request::<i32>(1);
                let _ = self.authenticate_request(2);
                use super::authenticate_request as auth;
            }
        "#;
        let a = audit_source(Path::new("dummy.rs"), src);
        // q! has 2, "INSERT /* c */ INTO layers" has 1 => 3
        assert_eq!(a.insert_layers, 3);
        // backup ignored; quoted schema (2) + REPLACE (1) + format!(concat!(...)) (1) + b"..." (1) => 5
        assert_eq!(a.insert_cache_entries, 5);
        // r#authenticate_request (1) + self.authenticate_request (1) + use rename (1) => 3
        assert_eq!(a.auth_req_refs, 3);
    }

    #[test]
    fn top_level_path_attr_in_non_mod_file_resolves_against_file_dir() {
        let dir = std::env::temp_dir().join(format!("v2-loc-guard-e1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        let lib = dir.join("src/lib.rs");
        let a_rs = dir.join("src/a.rs");
        let shared = dir.join("src/shared.rs");
        fs::write(&lib, "mod a;\n#[cfg(test)]\n#[path = \"shared.rs\"]\nmod shared_t;\n").unwrap();
        fs::write(&a_rs, "#[path = \"shared.rs\"]\npub mod shared;\n").unwrap();
        fs::write(&shared, "pub fn real() {}\n").unwrap();

        let lib_c = fs::canonicalize(&lib).unwrap();
        let a_c = fs::canonicalize(&a_rs).unwrap();
        let shared_c = fs::canonicalize(&shared).unwrap();

        let mut audits = BTreeMap::new();
        for p in [&lib_c, &a_c, &shared_c] {
            audits.insert(p.clone(), audit_source(p, &fs::read_to_string(p).unwrap()));
        }
        let test_only = classify_test_only_files(&[lib_c], &audits);
        assert!(!test_only.contains(&shared_c), "top-level #[path] in a.rs is prod-reachable");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smuggling_constructs_fail_closed() {
        let src = r#"
            #[cfg_attr(all(), cfg_attr(all(), path = "hidden.rs"))]
            mod decoy;
            macro_rules! hide { ($n:ident) => { mod $n; } }
            pub fn f() {
                let _ = std::include!("extra.rs");
                let _ = core::include_str!(env!("SQL_PATH"));
            }
        "#;
        let a = audit_source(Path::new("dummy.rs"), src);
        assert_eq!(a.violations.len(), 4, "expected 4 fail-closed violations: {:?}", a.violations);
    }

    #[test]
    fn prod_reachability_always_beats_cfg_test_path_alias() {
        let dir = std::env::temp_dir().join(format!("v2-loc-guard-reach-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/a")).unwrap();
        let lib = dir.join("src/lib.rs");
        let b_prod = dir.join("src/b.rs");
        let a_b_test = dir.join("src/a/b.rs");
        fs::write(&lib, "mod b;\nmod a {\n    #[cfg(test)]\n    mod b;\n}\n#[cfg(test)]\n#[path = \"b.rs\"]\nmod b_alias;\n")
            .unwrap();
        fs::write(&b_prod, "pub fn prod() {}\n").unwrap();
        fs::write(&a_b_test, "fn test_only() {}\n").unwrap();

        let lib_c = fs::canonicalize(&lib).unwrap();
        let b_prod_c = fs::canonicalize(&b_prod).unwrap();
        let a_b_test_c = fs::canonicalize(&a_b_test).unwrap();

        let mut audits = BTreeMap::new();
        for p in [&lib_c, &b_prod_c, &a_b_test_c] {
            audits.insert(p.clone(), audit_source(p, &fs::read_to_string(p).unwrap()));
        }
        let test_only = classify_test_only_files(&[lib_c], &audits);
        assert!(!test_only.contains(&b_prod_c), "prod module must never be excluded");
        assert!(test_only.contains(&a_b_test_c), "nested #[cfg(test)] mod must be excluded");
        let _ = fs::remove_dir_all(&dir);
    }
}
