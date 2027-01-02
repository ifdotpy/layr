//! CLI and MCP share one local worker, cursor and completion record.
use crate::{cmd_collab, cmd_surface::UnifiedRunOptions, context::CliCtx};
use anyhow::{Context, Result, anyhow, bail};
use layr_core::Repo;
use layr_run::Job;
use serde_json::{Value, from_str, json, to_string, to_value, to_writer};
use std::{
    io::{BufRead, BufReader, Write},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

#[derive(Default, Debug, clap::Args, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Control {
    /// Return the attempt ID once the local input is pinned.
    #[arg(long, conflicts_with_all = ["id", "memo", "bisect", "on_peer"])]
    pub bg: bool,
    /// Inspect a local attempt.
    #[arg(long, conflicts_with_all = ["rev", "check", "command", "work", "memo", "bisect"])]
    pub id: Option<String>,
    /// Block until the run ends and exit with its code. Event-driven: returns as soon as it finishes.
    #[arg(long, requires = "id")]
    pub wait: bool,
    /// Like --wait, but give up after SECS: report the live state with `timed_out` and exit 124.
    #[arg(long, requires = "id", conflicts_with = "cancel", value_name = "SECS")]
    pub timeout: Option<f64>,
    /// Stop the queued or running command and wait for cleanup.
    #[arg(long, requires = "id")]
    pub cancel: bool,
    /// Read up to 16 KiB from this byte offset.
    #[arg(long, requires = "id")]
    pub cursor: Option<u64>,
    /// Read a declared output instead of the log.
    #[arg(long, requires = "id")]
    pub artifact: Option<String>,
    /// Compare work against REV or, with --id, metrics against another run.
    #[arg(long, value_name = "REV_OR_ID")]
    pub compare: Option<String>,
    /// Isolate edits reproducing a line containing this failure substring (up to 64 runs).
    #[arg(long, value_name = "SUBSTR")]
    pub minimize: Option<String>,
}

/// `layr run --id ID --timeout` exit code, as for `timeout(1)`. The JSON `timed_out` field is authoritative.
pub const TIMEOUT_EXIT: i32 = 124;

impl Control {
    pub fn experiment(&self) -> bool {
        (self.compare.is_some() && self.id.is_none()) || self.minimize.is_some()
    }

    /// `None`: do not wait. `Some(None)`: wait until done. `Some(Some(limit))`: wait at most `limit`.
    pub fn wait_limit(&self) -> Result<Option<Option<Duration>>> {
        let limit = self.timeout.map(Duration::try_from_secs_f64).transpose().map_err(|e| anyhow!("invalid timeout: {e}"))?;
        Ok((self.wait || limit.is_some()).then_some(limit))
    }
}

fn launch(ctx: &CliCtx, opts: &UnifiedRunOptions) -> Result<Value> {
    let mut cmd = layr_objects::fsutil::layr_self_cmd()?;
    cmd.arg("--home")
        .arg(&ctx.home)
        .arg("-p")
        .arg(ctx.require_project()?)
        .arg("-l")
        .arg(ctx.active_line())
        .args(["--json", "run", "--worker"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let handoff = layr_objects::cost::handoff_in_flight(true);
    if handoff {
        cmd.env("LAYR_COST_HANDOFF", "1");
    }
    let mut worker = match cmd.spawn() {
        Ok(w) => w,
        Err(e) => {
            if handoff {
                layr_objects::cost::handoff_in_flight(false);
            }
            return Err(e.into());
        }
    };
    let (input, output) = (worker.stdin.take().unwrap(), worker.stdout.take().unwrap());
    std::thread::spawn(move || worker.wait());
    to_writer(input, opts)?;
    let mut line = String::new();
    BufReader::new(output).read_line(&mut line)?;
    let mut ack: Value = from_str(&line).context("worker exited before capturing input")?;
    if let Some(err) = ack["error"].as_str() {
        bail!("{err}");
    }
    if let Some(id) = ack["id"].as_str() {
        ack["next"] = json!([format!("layr run --id {id} --timeout 300")]);
    }
    Ok(ack)
}

pub fn dispatch(ctx: &CliCtx, opts: UnifiedRunOptions) -> Result<Value> {
    let repo = ctx.open_repo()?;
    if opts.work || opts.control.experiment() {
        crate::cmd_vcs::require_ctx_line(ctx, &repo, "--work, --compare and --minimize run the files of one line")?;
    }
    if opts.control.experiment() {
        return Ok(to_value(crate::experiment::run(ctx, opts)?)?);
    }
    let ctl = &opts.control;
    if let Some(id) = &ctl.id {
        let mut report = Job::inspect(&repo, id, ctl.wait_limit()?, ctl.cancel, ctl.cursor, ctl.artifact.as_deref())?;
        if let Some(base) = &ctl.compare
            && report["timed_out"] != true
        {
            let prior = Job::inspect(&repo, base, None, false, None, None)?;
            report["comparison"] = compare(&prior, &report);
        }
        return Ok(report);
    }
    if ctl.bg && !opts.worker {
        return launch(ctx, &opts);
    }
    let mut job = Job::new(&repo, opts.worker.then_some(|v| crate::output_json(&v.to_string())))?;
    if !ctx.json {
        job.relay = Some(|stderr, bytes| {
            if stderr {
                let _ = std::io::stderr().write_all(bytes);
            } else {
                crate::output(|out| out.write_all(bytes));
            }
        });
    }
    let job = Arc::new(job);
    let execution = cmd_collab::execute_run(ctx, &repo, opts, Some(job.clone()));
    finish(&repo, &job, execution)
}

pub fn finish(repo: &Repo, job: &Job, execution: Result<(layr_run::RunResult, Option<String>)>) -> Result<Value> {
    let (mut value, commit) = match execution {
        Ok((res, state_id)) => {
            if job.relay.is_some() {
                cmd_collab::print_run(repo, &res, state_id.as_deref());
            }
            if res.run.is_none()
                && let Err(e) = job.writer()?.write_all(layr_run::combined_log(&res.stdout, &res.stderr).as_bytes())
            {
                let _ = job.log_error.set(e.to_string());
            }
            let mut digest = crate::cmd_surface::build_run_digest(&res, job);
            digest.state_id = state_id;
            let mut v = to_value(digest)?;
            if let Some(path) = res.workspace_path {
                v["workspace_path"] = json!(path);
            }
            v["state"] = json!(if res.exit_code == 0 { "passed" } else { "failed" });
            (v, res.commit_oid)
        }
        Err(e) if job.notify.is_some() => {
            let state = if job.check().is_err() { "cancelled" } else { "error" };
            (json!({"state":state, "error":format!("{e:#}")}), String::new())
        }
        Err(e) => return Err(e),
    };
    let mut retain = || -> Result<()> {
        let _barrier = if let Some((outputs, _)) = job.outputs.get() {
            value.as_object_mut().unwrap().extend(outputs.as_object().unwrap().clone());
            None
        } else {
            Some(repo.pool.lock_gc_shared()?)
        };
        let file = job.reader()?;
        let mut oid = String::new();
        if file.metadata()?.len() > 0
            && let Some(id) = job.store(repo)
        {
            oid = id.to_hex();
            value["log_ref"] = json!(oid);
        }
        if let Some(e) = job.log_error.get() {
            value["log_error"] = json!(e);
        }
        let input = job.work.get().map(|w| to_string(&(&w.tree_id, &w.layer_heads))).transpose()?;
        repo.db.write(|tx| {
            tx.execute(
                "INSERT INTO run_logs(commit_oid, object_id, run_id, report, work_input) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![commit, oid, job.id, value.to_string(), input],
            )?;
            tx.execute("DELETE FROM run_logs WHERE seq <= (SELECT max(seq) - 32 FROM run_logs)", [])?;
            Ok(())
        })
    };
    if let Err(e) = retain() {
        let msg = format!("{e:#}");
        let obj = value.as_object_mut().unwrap();
        obj.remove("log_ref");
        obj.remove("artifacts");
        obj.insert("log_error".into(), json!(msg));
        let _ = job.log_error.set(msg);
        if job.notify.is_some() {
            job.fallback(&value)?;
        }
    }
    if job.relay.is_some()
        && let Some(e) = value["log_error"].as_str()
    {
        eprintln!("warning: run log: {e}");
    }
    Ok(value)
}

fn compare(base: &Value, current: &Value) -> Value {
    let mut result = json!({"baseline":base["id"]});
    let mut differences = vec![];
    fn fingerprint(report: &Value) -> Option<&str> {
        let run = &report["run"];
        run["comparison_fingerprint"].as_str().or_else(|| run["fingerprint"].as_str())
    }
    let (a, b) = (fingerprint(base), fingerprint(current));
    if a.is_none() || b.is_none() {
        differences.push("missing_fingerprint");
    } else if a != b {
        differences.push("fingerprint");
    }
    for key in ["lease", "kind"] {
        if base["run"][key] != current["run"][key] {
            differences.push(key);
        }
    }
    for key in ["slots", "exit_code"] {
        if base[key] != current[key] {
            differences.push(key);
        }
    }
    if !differences.is_empty() {
        result["status"] = json!("different_conditions");
        result["differences"] = json!(differences);
        return result;
    }
    let (Some(old), Some(new)) = (base["metrics"].as_object(), current["metrics"].as_object()) else {
        result["status"] = json!("missing_metrics");
        return result;
    };
    for key in old.keys().chain(new.keys().filter(|k| !old.contains_key(*k))) {
        let before = &base["metrics"][key];
        let now = &current["metrics"][key];
        result["metrics"][key] = match (before["value"].as_f64(), now["value"].as_f64(), now["unit"].as_str()) {
            _ if before.is_null() || now.is_null() => json!("missing"),
            (Some(a), Some(b), Some(unit)) if !unit.is_empty() && before["unit"] == unit && (b - a).is_finite() => {
                json!({"delta": b-a, "unit":unit})
            }
            _ => json!("incompatible"),
        };
    }
    result
}
