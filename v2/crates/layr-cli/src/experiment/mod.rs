//! Local, non-attesting experiments over one frozen working tree.
use layr_run_adapters::{self as adapters, Output};
mod edits;
mod minimize;
mod origins;

use crate::{cmd_collab, cmd_surface::UnifiedRunOptions, context::CliCtx, jobs};
use anyhow::{Context, Result, bail};
use layr_core::{Repo, run_delta::RunDelta};
use layr_run::{Job, RunSpec};
use serde::Serialize;
use std::io::Read;
use std::sync::Arc;

pub fn validate(opts: &UnifiedRunOptions) -> Result<()> {
    let ctl = &opts.control;
    if !ctl.experiment() {
        return Ok(());
    }
    if ctl.minimize.as_ref().is_some_and(|s| s.trim().is_empty() || s.contains(['\n', '\r'])) {
        bail!("--minimize requires one nonempty output line");
    }
    let memo = &opts.memo_options;
    if opts.remote.is_some()
        || !memo.env_keys.is_empty()
        || !memo.exclude.is_empty()
        || !memo.extra_inputs.is_empty()
        || memo.cache_failures
        || memo.no_cache
        || !(memo.workspace.as_os_str().is_empty() || memo.workspace == std::path::Path::new("."))
    {
        bail!("comparison cannot use remote or memo options");
    }
    if opts.rev.is_some()
        || ctl.id.is_some()
        || ctl.bg
        || opts.memo.is_some()
        || opts.bisect.is_some()
        || opts.on_peer.is_some()
        || opts.save_caches
        || opts.keep
        || opts.freeze_on_fail
        || opts.check.is_some() != opts.command.is_empty()
    {
        bail!(
            "comparison requires a local foreground check or command, without a positional revision, keep, freeze or cache publication"
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct Endpoint {
    id: String,
    tree: String,
    exit_code: i32,
    log_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    freshness: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Finding {
    Diagnostics(adapters::Diagnostics),
    Minimization(minimize::Minimization),
}

#[derive(Serialize)]
pub(crate) struct Report {
    base: Endpoint,
    current: Endpoint,
    changed_files: usize,
    runs: usize,
    exit_code: i32,
    #[serde(flatten)]
    finding: Finding,
}

struct Series<'a> {
    repo: &'a Repo,
    delta: RunDelta<'a>,
    spec: RunSpec,
    runs: usize,
}

impl Series<'_> {
    fn execute(&mut self, input: layr_core::repo::WorkTree, transient: bool) -> Result<(Arc<Job>, layr_run::RunResult)> {
        self.delta.verify_config()?;
        let mut job = Job::new(self.repo, None)?;
        job.transient = transient;
        job.work.set(input).expect("fresh job");
        let job = Arc::new(job);
        let spec = RunSpec { job: Some(job.clone()), ..self.spec.clone() };
        let result = layr_run::run_with_host(self.repo, spec, cmd_collab::run_host(self.repo), None)?;
        self.runs += 1;
        self.delta.verify_config()?;
        if let Some(error) = job.log_error.get() {
            bail!("incomplete log: {error}");
        }
        Ok((job, result))
    }

    fn log(job: &Job) -> Result<String> {
        let mut log = String::new();
        const LIMIT: u64 = 16 * 1024 * 1024;
        job.reader()?.take(LIMIT + 1).read_to_string(&mut log)?;
        if log.len() as u64 > LIMIT {
            bail!("comparison log exceeds 16 MiB");
        }
        Ok(log)
    }

    fn endpoint(&mut self, paths: &[String], current: bool) -> Result<(Endpoint, Output)> {
        let (job, result) = self.execute(self.delta.input(paths)?, false)?;
        let info = result.run.as_ref().context("missing local run information")?;
        let out = Output { id: info.id.clone(), code: result.exit_code, log: Self::log(&job)? };
        let tree = info.tree.clone();
        let freshness = current.then(|| info.freshness.clone());
        jobs::finish(self.repo, &job, Ok((result, None)))?;
        if let Some(error) = job.log_error.get() {
            bail!("cannot retain comparison: {error}");
        }
        Ok((Endpoint { id: job.id.clone(), tree, exit_code: out.code, log_ref: job.log_ref(), freshness }, out))
    }
}

pub fn run(ctx: &CliCtx, mut opts: UnifiedRunOptions) -> Result<Report> {
    let repo = ctx.open_repo()?;
    let delta = RunDelta::capture(&repo, &ctx.active_line(), opts.control.compare.as_deref().unwrap_or("HEAD"), opts.no_private)?;
    let all = delta.paths().to_vec();
    opts.work = true;
    let marker = opts.control.minimize.take();
    if marker.is_none() {
        opts.command = adapters::command(&opts.command);
    }
    let mut spec = cmd_collab::run_spec(ctx, opts)?;
    spec.isolate_work_cache = true;
    let mut series = Series { repo: &repo, delta, spec, runs: 0 };
    let (base, a) = series.endpoint(&[], false)?;
    let (mut current, b) = series.endpoint(&all, true)?;
    let (finding, exit_code) = if let Some(marker) = marker {
        let result = minimize::search(&mut series, &all, a, b, &marker)?;
        let code = if matches!(result, minimize::Minimization::OneMinimal { .. }) { 0 } else { 2 };
        (Finding::Minimization(result), code)
    } else {
        (Finding::Diagnostics(adapters::compare(&series.delta, &a, &b)?), b.code)
    };
    if !series.spec.sandbox.no_private && series.runs > 2 {
        current.freshness = Some(
            match series.delta.matches_work(&ctx.active_line()) {
                Ok(true) => "current",
                Ok(false) => "stale",
                Err(_) => "unknown",
            }
            .into(),
        );
    }
    Ok(Report { base, current, changed_files: all.len(), runs: series.runs, exit_code, finding })
}
