//! Map unchanged lines by their enclosing syntax, including multiline headers.
//! Intern headers once across the pair so a large item does not get rehashed
//! for every line of its body.
use proc_macro2::Span;
use std::collections::HashMap;
use syn::{
    spanned::Spanned,
    token::Brace,
    visit::{self, Visit},
};

type Declarations<'a> = HashMap<(usize, &'a str), usize>;
struct Scopes<'a, 'b> {
    text: &'a str,
    declarations: &'b mut Declarations<'a>,
    lines: Vec<usize>,
}

impl Scopes<'_, '_> {
    // Containers have stable headers. For other declarations require the
    // complete item to match, so e.g. two fields in distinct types cannot alias.
    fn mark(&mut self, span: Span, body: Option<&Brace>) {
        let start = span.start().line;
        let end = body.map_or_else(|| span.byte_range().end, |b| b.span.open().byte_range().start);
        let Some(header) = self.text.get(span.byte_range().start..end) else { return };
        let Some(lines) = self.lines.get_mut(start..=span.end().line) else { return };
        let next = self.declarations.len() + 1;
        let id = *self.declarations.entry((lines[0], header.trim())).or_insert(next);
        lines.fill(id);
    }
}

impl<'ast> Visit<'ast> for Scopes<'_, '_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::Item::*;
        let body = match item {
            Impl(i) => Some(&i.brace_token),
            Mod(m) => m.content.as_ref().map(|(brace, _)| brace),
            Trait(t) => Some(&t.brace_token),
            Fn(f) => Some(&f.block.brace_token),
            _ => None,
        };
        self.mark(item.span(), body);
        visit::visit_item(self, item)
    }
    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let body = if let syn::ImplItem::Fn(f) = item { Some(&f.block.brace_token) } else { None };
        self.mark(item.span(), body);
        visit::visit_impl_item(self, item)
    }
    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let body = if let syn::TraitItem::Fn(f) = item { f.default.as_ref().map(|b| &b.brace_token) } else { None };
        self.mark(item.span(), body);
        visit::visit_trait_item(self, item)
    }
}

fn anchors<'a>(text: &'a str, declarations: &mut Declarations<'a>) -> HashMap<(usize, &'a str), usize> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(file) = syn::parse_file(text) else { return HashMap::new() };
    // syn drops the shebang but retains its newline for line numbering.
    let text = &text[file.shebang.as_ref().map_or(0, String::len)..];
    let mut scopes = Scopes { text, declarations, lines: vec![0; text.lines().count() + 1] };
    scopes.visit_file(&file);
    let mut map = HashMap::new();
    for (i, (line, context)) in text.lines().zip(scopes.lines.into_iter().skip(1)).enumerate() {
        if context != 0 && !line.trim().is_empty() {
            map.entry((context, line)).and_modify(|n| *n = 0).or_insert(i + 1);
        }
    }
    map
}

pub fn origins(before: &str, after: &str) -> HashMap<usize, usize> {
    let mut declarations = HashMap::new();
    let old = anchors(before, &mut declarations);
    anchors(after, &mut declarations)
        .into_iter()
        .filter_map(|(key, n)| {
            let prior = *old.get(&key)?;
            (prior > 0 && n > 0).then_some((n, prior))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn moves_between_declarations_never_reuse_the_old_location() {
        for template in [
            "struct NAME {\n    a: TYPE,\n}",
            "enum NAME {\n    Field(TYPE),\n}",
            "fn NAME(\n    a: TYPE,\n) {}",
            "impl<T> NAME<T>\nwhere\n    T: TYPE,\n{}",
            "const NAME: u8 =\n    TYPE;",
            "static NAME: u8 =\n    TYPE;",
            "trait NAME {\n    type Value: TYPE;\n}",
            "impl NAME {\n    const V: u8 =\n        TYPE;\n}",
        ] {
            let make = |a: &str, b: &str| {
                format!(
                    "\u{feff}#!/usr/bin/env run\n{}\n{}\n",
                    template.replace("NAME", "A").replace("TYPE", a),
                    template.replace("NAME", "B").replace("TYPE", b)
                )
            };
            let old = make("Missing", "Ok");
            let new = make("Ok", "Missing");
            let location = new.lines().position(|l| l.contains("Missing")).unwrap() + 1;
            assert!(!super::origins(&old, &new).contains_key(&location), "{template}");
            assert_eq!(super::origins(&new, &new).get(&location), Some(&location), "{template}");
        }
    }
}
