//! Compact revset evaluator (ADR-0004):
//! Supports `@`, `head`, `root()`, `<ref>`, `<change_id>`, `<oid_prefix>`,
//! `x~N`, `x^`, `a..b`, `ancestors(x, n)`, `conflicts()`, `mine()`,
//! `author(pat)`, `grep(pat)`, `file(prefix)`, `a | b`, `a & b`, `~a`.

use anyhow::{anyhow, bail, Result};
use std::collections::{HashSet, VecDeque};

pub trait RevsetContext {
    fn resolve_atom(&self, atom: &str) -> Result<Vec<String>>;
    fn parents(&self, oid: &str) -> Result<Vec<String>>;
    fn all_commits(&self) -> Result<Vec<String>>;
    fn conflict_commits(&self) -> Result<Vec<String>>;
    fn mine_commits(&self) -> Result<Vec<String>>;
    fn author_commits(&self, _pattern: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn grep_commits(&self, _pattern: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn file_commits(&self, _prefix: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

pub fn eval_revset(ctx: &dyn RevsetContext, expr: &str) -> Result<Vec<String>> {
    let s = expr.trim();
    if s.is_empty() {
        bail!("empty revset expression");
    }

    // Union: a | b
    if let Some((l, r)) = split_top_level(s, "|") {
        let mut out = eval_revset(ctx, l)?;
        let mut seen: HashSet<String> = out.iter().cloned().collect();
        for oid in eval_revset(ctx, r)? {
            if seen.insert(oid.clone()) {
                out.push(oid);
            }
        }
        return Ok(out);
    }

    // Intersection: a & b
    if let Some((l, r)) = split_top_level(s, "&") {
        let lhs = eval_revset(ctx, l)?;
        let rhs: HashSet<String> = eval_revset(ctx, r)?.into_iter().collect();
        return Ok(lhs.into_iter().filter(|x| rhs.contains(x)).collect());
    }

    // Range: a..b = ancestors(b) \ ancestors(a)
    if let Some((l, r)) = split_top_level(s, "..") {
        let lhs_roots = eval_revset(ctx, l)?;
        let rhs_roots = eval_revset(ctx, r)?;
        let excl = collect_ancestors(ctx, &lhs_roots, None, None)?;
        let excl_set: HashSet<String> = excl.into_iter().collect();
        return collect_ancestors(ctx, &rhs_roots, None, Some(&excl_set));
    }

    // Negation: ~a
    if let Some(rest) = s.strip_prefix('~') {
        let drop: HashSet<String> = eval_revset(ctx, rest)?.into_iter().collect();
        return Ok(ctx.all_commits()?.into_iter().filter(|x| !drop.contains(x)).collect());
    }

    // Parenthesized expression
    if s.starts_with('(') && s.ends_with(')') && matching_outer_parens(s) {
        return eval_revset(ctx, &s[1..s.len() - 1]);
    }

    // Functions
    if s == "conflicts()" {
        return ctx.conflict_commits();
    }
    if s == "mine()" {
        return ctx.mine_commits();
    }
    if let Some(inner) = s.strip_prefix("author(").and_then(|x| x.strip_suffix(')')) {
        let pat = inner.trim().trim_matches('"').trim_matches('\'');
        return ctx.author_commits(pat);
    }
    if let Some(inner) = s.strip_prefix("grep(").and_then(|x| x.strip_suffix(')')) {
        let pat = inner.trim().trim_matches('"').trim_matches('\'');
        return ctx.grep_commits(pat);
    }
    if let Some(inner) = s.strip_prefix("file(").and_then(|x| x.strip_suffix(')')) {
        let pat = inner.trim().trim_matches('"').trim_matches('\'');
        return ctx.file_commits(pat);
    }
    if s == "root()" {
        let mut roots = Vec::new();
        for c in ctx.all_commits()? {
            if ctx.parents(&c)?.is_empty() {
                roots.push(c);
            }
        }
        return Ok(roots);
    }
    if let Some(inner) = s.strip_prefix("ancestors(").and_then(|x| x.strip_suffix(')')) {
        if let Some((target, depth_str)) = split_top_level(inner, ",") {
            let depth: usize = depth_str.trim().parse().map_err(|_| anyhow!("invalid ancestors depth '{depth_str}'"))?;
            let roots = eval_revset(ctx, target)?;
            return collect_ancestors(ctx, &roots, Some(depth), None);
        } else {
            let roots = eval_revset(ctx, inner)?;
            return collect_ancestors(ctx, &roots, None, None);
        }
    }

    // Suffix parent modifiers: x~N or x^
    if let Some(base) = s.strip_suffix('^') {
        let cur = eval_revset(ctx, base)?;
        let mut out = Vec::new();
        for c in cur {
            if let Some(p) = ctx.parents(&c)?.into_iter().next() {
                out.push(p);
            }
        }
        return Ok(out);
    }
    if let Some((base, n_str)) = s.rsplit_once('~') {
        if !base.is_empty() && n_str.chars().all(|ch| ch.is_ascii_digit()) && !n_str.is_empty() {
            let n: usize = n_str.parse()?;
            let mut cur = eval_revset(ctx, base)?;
            for _ in 0..n {
                let mut next = Vec::new();
                for c in cur {
                    if let Some(p) = ctx.parents(&c)?.into_iter().next() {
                        next.push(p);
                    }
                }
                cur = next;
            }
            return Ok(cur);
        }
    }

    ctx.resolve_atom(s)
}

fn collect_ancestors(
    ctx: &dyn RevsetContext,
    roots: &[String],
    max_depth: Option<usize>,
    stop_at: Option<&HashSet<String>>,
) -> Result<Vec<String>> {
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let mut q: VecDeque<(String, usize)> = VecDeque::new();
    for r in roots {
        if stop_at.is_some_and(|s| s.contains(r)) {
            continue;
        }
        if visited.insert(r.clone()) {
            q.push_back((r.clone(), 0));
        }
    }
    while let Some((oid, depth)) = q.pop_front() {
        order.push(oid.clone());
        if max_depth.is_some_and(|m| depth >= m) {
            continue;
        }
        for p in ctx.parents(&oid)? {
            if stop_at.is_some_and(|s| s.contains(&p)) {
                continue;
            }
            if visited.insert(p.clone()) {
                q.push_back((p, depth + 1));
            }
        }
    }
    Ok(order)
}

fn split_top_level<'a>(s: &'a str, sep: &str) -> Option<(&'a str, &'a str)> {
    let mut depth = 0usize;
    let bytes = s.as_bytes();
    let sb = sep.as_bytes();
    let mut i = 0;
    while i + sb.len() <= bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && &bytes[i..i + sb.len()] == sb {
            return Some((s[..i].trim(), s[i + sb.len()..].trim()));
        }
        i += 1;
    }
    None
}

fn matching_outer_parens(s: &str) -> bool {
    let mut depth = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && i < s.len() - 1 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}
