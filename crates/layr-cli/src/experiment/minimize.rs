//! Delta debugging. An unrelated error is neither a pass nor the target failure.
use super::{
    Output, Series,
    edits::{Plan, Trial},
};
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Target,
    Pass,
    Other,
}

struct Target<'a> {
    marker: &'a str,
    code: i32,
}
impl Target<'_> {
    fn count(&self, log: &str) -> usize {
        log.lines().filter(|line| line.contains(self.marker)).count()
    }

    fn classify(&self, code: i32, log: &str) -> Outcome {
        let matches = self.count(log);
        match (code, matches) {
            (0, 0) => Outcome::Pass,
            (n, m) if n > 0 && n == self.code && m >= 1 => Outcome::Target,
            _ => Outcome::Other,
        }
    }

    fn probe(&self, s: &mut Series<'_>, input: layr_core::repo::WorkTree) -> Result<Outcome> {
        let (job, result) = s.execute(input, true)?;
        Ok(self.classify(result.exit_code, &Series::log(&job)?))
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Minimization {
    InvalidEndpoints {
        base_exit: i32,
        base_matches: usize,
        work_exit: i32,
        work_matches: usize,
    },
    Unstable,
    BudgetExhausted {
        candidate: Vec<String>,
        unrelated: usize,
    },
    Unresolved {
        candidate: Vec<String>,
        unrelated: usize,
    },
    OneMinimal {
        paths: Vec<String>,
        granularity: Granularity,
        unrelated: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        stopped: Option<Stop>,
        #[serde(flatten)]
        evidence: super::edits::Evidence,
    },
}
#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Granularity {
    File,
    Hunk,
    Line,
}

const BUDGET: usize = 64;

#[derive(Default)]
struct Search {
    // Different partitions can produce identical bytes, including previously
    // tested file subsets. Detect unstable replays across all three stages.
    cache: BTreeMap<String, Outcome>,
    other: usize,
    attempts: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Stop {
    Unstable,
    BudgetExhausted,
    Unresolved,
}

impl Search {
    fn reduce(
        &mut self,
        s: &mut Series<'_>,
        target: &Target,
        best: &mut Vec<usize>,
        trial: impl Fn(&[usize]) -> Option<Trial>,
    ) -> Result<Option<Stop>> {
        macro_rules! probe {
            ($items:expr, $force:expr) => {{
                // Identical edits can generate thousands of cache hits. Bound
                // tree construction and invalid subsets as well as executions.
                if s.runs >= BUDGET || self.attempts >= 4 * BUDGET {
                    return Ok(Some(Stop::BudgetExhausted));
                }
                self.attempts += 1;
                if let Some(t) = trial($items).filter(|t| s.delta.can_mix(&t.paths)) {
                    let input = s.delta.input_with(&t.paths, &t.contents)?;
                    let key = input.tree_id.clone();
                    if !$force && let Some(&known) = self.cache.get(&key) {
                        known
                    } else {
                        let outcome = target.probe(s, input)?;
                        if outcome == Outcome::Other {
                            self.other += 1
                        }
                        if self.cache.insert(key, outcome).is_some_and(|old| old != outcome) {
                            return Ok(Some(Stop::Unstable));
                        }
                        outcome
                    }
                } else {
                    // This subset cannot be materialized. No command ran.
                    Outcome::Other
                }
            }};
        }
        // Drop whole blocks first, then split the ones that could not be removed.
        let mut pending = Vec::new();
        pending.push(0..best.len());
        while let Some(block) = pending.pop() {
            if block.len() > 1 {
                let mid = block.start + block.len() / 2;
                for part in [block.start..mid, mid..block.end] {
                    let smaller: Vec<_> = best.iter().copied().filter(|p| !part.contains(p)).collect();
                    if probe!(&smaller, false) == Outcome::Target {
                        *best = smaller;
                    } else {
                        pending.push(part);
                    }
                }
            }
        }
        // A previously necessary unit can become redundant after other removals.
        let mut i = 0;
        while i < best.len() {
            let mut smaller = best.clone();
            smaller.remove(i);
            if probe!(&smaller, false) == Outcome::Target {
                *best = smaller;
                i = 0;
            } else {
                i += 1
            }
        }
        // Replay the witness and every single deletion, bypassing the cache.
        if probe!(best, true) != Outcome::Target {
            return Ok(Some(Stop::Unstable));
        }
        for i in 0..best.len() {
            let mut smaller = best.clone();
            smaller.remove(i);
            if probe!(&smaller, true) != Outcome::Pass {
                return Ok(Some(Stop::Unresolved));
            }
        }
        Ok(None)
    }
}

fn expand(groups: &[Range<usize>], chosen: &[usize]) -> Vec<usize> {
    chosen.iter().flat_map(|&i| groups[i].clone()).collect()
}

pub(super) fn search(s: &mut Series, all: &[String], base: Output, current: Output, marker: &str) -> Result<Minimization> {
    use Minimization::*;
    let target = Target { marker, code: current.code };
    let base_matches = target.count(&base.log);
    let work_matches = target.count(&current.log);
    if all.is_empty()
        || target.classify(base.code, &base.log) != Outcome::Pass
        || target.classify(current.code, &current.log) != Outcome::Target
    {
        return Ok(InvalidEndpoints { base_exit: base.code, base_matches, work_exit: current.code, work_matches });
    }
    drop((base, current));
    let mut search = Search::default();
    for (paths, expected) in [(&[][..], Outcome::Pass), (all, Outcome::Target)] {
        let input = s.delta.input(paths)?;
        search.cache.insert(input.tree_id.clone(), expected);
        if target.probe(s, input)? != expected {
            return Ok(Unstable);
        }
    }
    let files = |ids: &[usize]| Trial { paths: ids.iter().map(|&i| all[i].clone()).collect(), ..Trial::default() };
    let mut chosen: Vec<_> = (0..all.len()).collect();
    // For one file the endpoint replays already tested both possibilities.
    if all.len() > 1
        && let Some(stop) = search.reduce(s, &target, &mut chosen, |ids| Some(files(ids)))?
    {
        let candidate = files(&chosen).paths;
        let unrelated = search.other;
        return Ok(match stop {
            Stop::Unstable => Unstable,
            Stop::BudgetExhausted => BudgetExhausted { candidate, unrelated },
            Stop::Unresolved => Unresolved { candidate, unrelated },
        });
    }
    let paths = files(&chosen).paths;
    let plan = Plan::new(&s.delta, &paths)?;
    let mut granularity = Granularity::File;
    let mut stopped = None;
    let mut selected: Vec<_> = plan.hunks.iter().cloned().flatten().collect();
    let mut groups = plan.hunks.clone();
    let mut count = paths.len();
    for level in [Granularity::Hunk, Granularity::Line] {
        // A one-to-one partition already has the previous level's replay proof.
        if groups.len() > count {
            let mut keep: Vec<_> = (0..groups.len()).collect();
            let trial = |ids: &[usize]| plan.trial(&expand(&groups, ids));
            match search.reduce(s, &target, &mut keep, trial)? {
                Some(Stop::Unstable) => return Ok(Unstable),
                Some(stop) => {
                    stopped = Some(stop);
                    break;
                }
                None => {
                    selected = expand(&groups, &keep);
                    count = keep.len();
                }
            }
        }
        granularity = level;
        if level == Granularity::Hunk {
            groups = selected.iter().map(|&i| i..i + 1).collect();
        }
    }
    let evidence = plan.describe(s, &selected);
    if evidence.locations.is_empty() {
        granularity = Granularity::File;
    }
    Ok(OneMinimal { paths, granularity, unrelated: search.other, stopped, evidence })
}
