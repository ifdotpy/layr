#![cfg_attr(test, allow(clippy::disallowed_methods))]
//! Unified ephemeral `Workspace::run`, `bisect`, `--on <peer>` LAN offload,
//! and automated `drain_merge_queue` with Atomic Merge-with-Warm-Cache (ADR-0006, ADR-0007).

mod job;
pub use job::Job;
pub mod lease;
pub mod sandbox;
pub use lease::{LEASE_TICKET_ENV, LeaseMode, MachineLease, RUN_SLOTS_ENV, resolve_lease_mode};
pub use sandbox::{SandboxPolicy, build_sandboxed_command};

use std::mem::DropGuard;

use LeaseMode::*;
use anyhow::{Context, Result, anyhow, bail};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use layr_cache::{adapters::check_tools, store::RestoreBatch, *};
use layr_collab::*;
use layr_core::{
    CheckDecl, LineRecord, Repo, UnionMerge, git_remotes::sync_git_info_exclude, history::split_parent_suffix, new_change_id,
    now_unix, repo::RunPin, short_oid,
};
use layr_net::{
    AttachmentRecord as NetAttachmentRecord, PeerClient, PushOptions, RemoteRunHandler, RemoteRunRequest, RemoteRunResponse,
    RemoteTransport, compute_allowed_layers, resolve_remote_policy, sync_push_with_options,
};
use layr_objects::fsutil::lossy;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, to_vec};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    env,
    env::consts::{ARCH, OS},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default)]
pub struct RunSpec {
    /// Target commit that supplies local checks for a non-attesting preview.
    pub preview: Option<String>,
    pub job: Option<Arc<Job>>,
    pub work: bool,
    pub rev: String,
    pub line_context: Option<String>,
    /// When set (protected ref gate or merge queue), resolve `[checks.*]` definitions strictly
    /// from this target ref's committed `layr.toml` + project config (never candidate working copy).
    pub trusted_config_ref: Option<String>,
    pub command: Vec<String>,
    pub check_name: Option<String>,
    pub on_peer: Option<String>,
    pub save_caches: bool,
    pub keep_workspace: bool,
    pub env: BTreeMap<String, String>,
    pub sandbox: SandboxPolicy,
    pub lease: LeaseMode,
    /// Disable per-line `run --work` scratch cache reuse (used by `--compare` / `--minimize`).
    pub isolate_work_cache: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunResult {
    #[serde(default)]
    pub run: Option<layr_api::RunInfo>,
    pub commit_oid: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub runner_peer: String,
    pub workspace_path: Option<String>,
    pub check_attachment_id: Option<String>,
    pub saved_caches: Vec<CacheEntryRecord>,
    /// Caches this run asked to save but did not publish, with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_caches: Vec<SkippedSave>,
    #[serde(default)]
    pub work_slots_saved: usize,
    #[serde(default)]
    pub skipped_unchanged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_from_commit: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BisectResult {
    pub first_bad_oid: String,
    pub steps: usize,
    pub tested: Vec<(String, i32)>,
}

/// Checks and compact run digests must refer to the same log object.
pub fn combined_log(stdout: &str, stderr: &str) -> String {
    let sep = if stderr.is_empty() || stdout.is_empty() || stdout.ends_with('\n') { "" } else { "\n" };
    format!("{stdout}{sep}{stderr}")
}

/// Collect visible encrypted/stacked layer heads overlaid into a local run workspace.
pub fn collect_visible_private_heads(repo: &Repo, no_private: bool) -> BTreeMap<String, String> {
    let mut heads = BTreeMap::new();
    if !no_private && let Ok(keys) = repo.layer_keys() {
        for lname in keys.keys() {
            if let Ok(Some(r)) = repo.get_ref(lname, &format!("refs/layers/{lname}/heads/main"))
                && repo.is_layer_head_readable(lname, &r.target_oid)
            {
                heads.insert(lname.clone(), r.target_oid);
            }
        }
    }
    heads
}

// A declared tool list opts into a stable environment for local checks.
// Snapshot once so both probes and execution see the bytes used for reuse.
type CheckEnv = BTreeMap<OsString, OsString>;

fn check_environment(repo: &Repo, spec: &RunSpec) -> CheckEnv {
    let mut env: CheckEnv = env::vars_os().collect();
    env.insert("LAYR_HOME".into(), repo.home.as_os_str().into());
    env.remove(OsStr::new("LAYR_PROJECT"));
    env.remove(OsStr::new("LAYR_LINE"));
    env.extend(spec.env.iter().map(|(k, v)| (k.into(), v.into())));
    // Only the acquired lease can supply a ticket, including validated re-entry.
    for name in ["LAYR_RUN_ID", "LAYR_COMMIT", LEASE_TICKET_ENV] {
        env.remove(OsStr::new(name));
    }
    env
}

struct Fingerprints {
    strict: String,
    comparison: Option<String>,
}

fn check_fingerprint(
    spec: &RunSpec,
    decl: &CheckDecl,
    heads: &BTreeMap<String, String>,
    env: &CheckEnv,
    mut command: impl FnMut(&str) -> Option<process::Command>,
) -> Option<Fingerprints> {
    let mut path = BTreeMap::new();
    if let Some(value) = env.get(OsStr::new("PATH")) {
        path.insert("PATH".into(), value.to_str()?.into());
    }
    let tools = check_tools(decl.tools.as_deref()?, &path, |bin| {
        let mut probe = command(bin)?;
        probe.env_clear().envs(env);
        Some(probe)
    })?;
    let mut inputs = decl.inputs.clone();
    inputs.sort();
    let leased = !matches!(spec.lease, Disabled);
    let data = to_vec(&(
        "layr-check-fp-v5",
        OS,
        ARCH,
        &spec.check_name,
        &spec.command,
        inputs,
        tools,
        &decl.metrics,
        &spec.sandbox,
        leased,
        heads,
    ))
    .ok()?;
    let mut hash = blake3::Hasher::new();
    hash.update(&data);
    // Domain-separate an explicit comparison policy, even an empty one.
    let comparison = decl.compare_env.as_ref().filter(|_| decl.metrics.is_some()).map(|names| {
        let mut selected = hash.clone();
        selected.update(b"compare-env-v1\0");
        for name in names.iter().collect::<BTreeSet<_>>() {
            selected.update(name.as_bytes()).update(&[0]);
            match env.get(OsStr::new(name)) {
                Some(value) => {
                    selected.update(&[1]).update(value.as_encoded_bytes()).update(&[0]);
                }
                None => {
                    selected.update(&[0]);
                }
            }
        }
        selected.finalize().to_hex().to_string()
    });
    // Environment names and values cannot contain NUL. Empty and absent differ.
    for (key, value) in env {
        hash.update(key.as_encoded_bytes()).update(&[0]);
        hash.update(value.as_encoded_bytes()).update(&[0]);
    }
    Some(Fingerprints { strict: hash.finalize().to_hex().to_string(), comparison })
}

fn compile_input_globs(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let g =
            GlobBuilder::new(pat).literal_separator(true).build().with_context(|| format!("invalid check input glob '{pat}'"))?;
        builder.add(g);
    }
    Ok(builder.build()?)
}

/// Preflight check: if a declared named check has non-empty `inputs` globs, walk first-parent
/// ancestors of `commit_oid` to find the nearest verified executed check attestation with the
/// same fingerprint where no matching input path changed. If the latest executed result on an
/// ancestor failed, refuses reuse immediately. On hit, records a signed check attachment on
/// `commit_oid` (`reused_from_commit`) so exact-commit merge gates accept it.
pub fn try_reuse_unchanged_check(
    repo: &Repo,
    commit_oid: &str,
    check_name: &str,
    decl: &CheckDecl,
    command: &[String],
    expected_fp: &str,
) -> Result<Option<RunResult>> {
    if decl.inputs.is_empty() {
        return Ok(None);
    }
    let glob_set = compile_input_globs(&decl.inputs)?;
    fn field<'a>(att: &'a AttachmentRecord, name: &str) -> Option<&'a str> {
        att.payload.get(name)?.as_str()
    }
    let failed = |att: &AttachmentRecord| att.payload.get("exit_code").and_then(|v| v.as_i64()) != Some(0);
    let executed = |att: &AttachmentRecord| {
        field(att, "check") == Some(check_name)
            && att.payload.get("reused_from_commit").is_none()
            && verify_attachment(repo, att).unwrap_or(false)
    };

    let mut cur = Some(commit_oid.to_string());
    let (mut seen, mut steps) = (HashSet::new(), 0usize);
    while let Some(cand_oid) = cur {
        if !seen.insert(cand_oid.clone()) || steps >= 100 {
            break;
        }
        steps += 1;
        let atts = list_attachments(repo, Some("commit"), Some(&cand_oid), Some(AttachmentKind::Check))?;
        let verified_exec: Vec<_> = atts.iter().filter(|att| executed(att)).collect();
        let latest_match =
            verified_exec.iter().enumerate().rev().find(|(_, att)| field(att, "check_fingerprint") == Some(expected_fp));
        let any_failure = |min_ts: Option<(i64, usize)>| {
            verified_exec
                .iter()
                .enumerate()
                .any(|(idx, att)| failed(att) && min_ts.is_none_or(|(ts, m_idx)| att.created_at >= ts || idx > m_idx))
        };
        if let Some((match_idx, anc_att)) = latest_match {
            if failed(anc_att) || any_failure(Some((anc_att.created_at, match_idx))) {
                break;
            }
            let changed_paths = repo
                .changed_paths_between(&cand_oid, commit_oid)?
                .ok_or_else(|| anyhow!("unable to diff '{cand_oid}'..'{commit_oid}'"))?;
            if !changed_paths.iter().any(|p| glob_set.is_match(p)) {
                if cand_oid != commit_oid {
                    let mut q = VecDeque::from([commit_oid.to_string()]);
                    let (mut bfs_seen, mut budget) = (HashSet::from([cand_oid.clone()]), 0usize);
                    while let Some(oid) = q.pop_front() {
                        if !bfs_seen.insert(oid.clone()) {
                            continue;
                        }
                        budget += 1;
                        if budget > 100 {
                            return Ok(None);
                        }
                        if oid != commit_oid
                            && list_attachments(repo, Some("commit"), Some(&oid), Some(AttachmentKind::Check))?
                                .iter()
                                .any(|att| failed(att) && executed(att))
                        {
                            return Ok(None);
                        }
                        let Some(c) = repo.get_commit(&oid)? else {
                            return Ok(None);
                        };
                        for p in c.parents {
                            if !bfs_seen.contains(&p) {
                                q.push_back(p);
                            }
                        }
                    }
                }
                let new_att = attach_with_blobs(
                    repo,
                    "commit",
                    commit_oid,
                    AttachmentKind::Check,
                    json!({
                        "check": check_name, "exit_code": 0, "duration_ms": 0, "command": command,
                        "os": OS, "arch": ARCH, "check_fingerprint": expected_fp,
                        "reused_from_commit": cand_oid, "reused_attachment_id": anc_att.id, "exact_tree_reuse": changed_paths.is_empty(),
                    }),
                    vec![],
                )?;
                return Ok(Some(RunResult {
                    commit_oid: commit_oid.to_string(),
                    runner_peer: repo.global_cfg.peer.id.clone(),
                    check_attachment_id: Some(new_att.id),
                    skipped_unchanged: true,
                    reused_from_commit: Some(cand_oid),
                    ..Default::default()
                }));
            }
            break;
        } else if any_failure(None) {
            break;
        }
        cur = repo.get_commit(&cand_oid)?.and_then(|c| c.parents.into_iter().next());
    }
    Ok(None)
}

/// Single unified ephemeral execution entrypoint (`ADR-0007`).
/// Handles local ad-hoc runs, named `--check` runs, and `--on <peer>` LAN offload.
#[cfg(test)]
pub fn run_workspace(repo: &Repo, spec: RunSpec) -> Result<RunResult> {
    run_with_host(repo, spec, None, None)
}

/// The host owns the kernel mount. Lease, execution, attestation and cleanup
/// have the same ordering for mounted and materialized workspaces.
pub trait RunHost {
    fn mount(&self, repo: &Repo, line: &LineRecord, warm: &mut FuseWarmCaches) -> Result<()>;
    /// Paths the mount changed since `token` (`"0"`: since it was mounted) and the token for the
    /// next query. The log covers writes, explicit time changes, links and moves. `None`: the
    /// mount is gone.
    fn changes(&self, repo: &Repo, id: &str, token: &str) -> Option<(String, Vec<String>)>;
    fn unmount(&self, repo: &Repo, id: &str) -> bool;
}

pub type FailureHook<'a> = &'a dyn Fn(&Path, &RunSpec, i32, &BTreeMap<PathBuf, (PathBuf, i64)>);

pub fn run_with_host(
    repo: &Repo,
    spec: RunSpec,
    host: Option<&dyn RunHost>,
    on_failure: Option<FailureHook<'_>>,
) -> Result<RunResult> {
    run_impl(repo, spec, host, on_failure, None)
}

/// Keep staged roots alive across checks, without blocking a later check that invokes GC.
/// Only the target compare-and-swap publishes these roots.
#[derive(Default)]
pub struct GateCaches {
    entries: Vec<CacheEntryRecord>,
    _pin: Option<RunPin>,
}

impl GateCaches {
    pub fn run(&mut self, repo: &Repo, spec: RunSpec) -> Result<RunResult> {
        run_impl(repo, spec, None, None, Some(self))
    }

    pub fn roots(&self) -> Vec<WarmCacheAttach> {
        self.entries.iter().map(CacheEntryRecord::warm_root).collect()
    }

    /// A later check replaces the roots it saved and keeps the others. The combined set is
    /// pinned before the old pin is dropped.
    fn stage(&mut self, repo: &Repo, entries: Vec<CacheEntryRecord>) -> Result<()> {
        fn key(c: &CacheEntryRecord) -> (&str, &str, &str, &str) {
            (&c.cache_name, &c.os, &c.arch, raw_toolchain(&c.toolchain))
        }
        let mut merged: Vec<_> =
            self.entries.iter().filter(|old| entries.iter().all(|new| key(new) != key(old))).cloned().collect();
        merged.extend(entries);
        let pin = repo.pin_cache_trees(&merged.iter().map(|c| c.tree_id).collect::<Vec<_>>())?;
        *self = Self { entries: merged, _pin: Some(pin) };
        Ok(())
    }
}

fn run_impl(
    repo: &Repo,
    mut spec: RunSpec,
    host: Option<&dyn RunHost>,
    on_failure: Option<FailureHook<'_>>,
    gate: Option<&mut GateCaches>,
) -> Result<RunResult> {
    repo.check_rev_git_head_synced(spec.line_context.as_deref(), &spec.rev)?;
    let commit_oid = repo
        .resolve_single_rev(spec.line_context.as_deref(), "main", &spec.rev)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{}'", spec.rev))?;
    let rev_trimmed = spec.rev.trim();
    let is_head_rev = matches!(rev_trimmed, "@" | "HEAD" | "head");
    let line_name = if is_head_rev { spec.line_context.as_deref().unwrap_or("main") } else { rev_trimmed };
    let mut tracks_line = spec.work;
    if (is_head_rev || split_parent_suffix(rev_trimmed).is_none())
        && let Some(line) = repo.get_line(line_name)?
        && line.layer_heads.get("main").map(String::as_str) == Some(commit_oid.as_str())
    {
        let branch = line.attached_ref.unwrap_or_else(|| format!("refs/heads/{line_name}"));
        if let Some(tip) = repo.get_ref("main", &branch)?
            && tip.target_oid != commit_oid
            && repo.is_ancestor(&commit_oid, &tip.target_oid)?
        {
            cache_warning(
                spec.job.as_deref(),
                format!("line '{line_name}' is behind {branch}; pass {branch} to run the newer commit"),
            );
        }
        if !is_head_rev {
            spec.line_context = Some(line.name);
            tracks_line = true;
        } else if spec.line_context.is_some() {
            tracks_line = true;
        }
    }

    if spec.preview.is_some() {
        if spec.work || spec.keep_workspace || spec.check_name.is_none() || !spec.command.is_empty() || host.is_some() {
            bail!("preview requires a local declared check on a merge candidate");
        }
        spec.sandbox.enabled = true;
        spec.sandbox.no_private = true;
    }
    if spec.work && (spec.rev != "@" || spec.on_peer.is_some() || spec.trusted_config_ref.is_some() || spec.save_caches) {
        bail!("--work requires a local line without a revision, --on or --save-caches");
    }
    let explicit_cmd_override = !spec.command.is_empty();
    let mut declared_check = None;
    if let Some(name) = &spec.check_name
        && !explicit_cmd_override
    {
        let mut cfg = if let Some(base) = &spec.preview {
            repo.load_effective_config_at_commit(Some(base))?
        } else if let Some(target) = &spec.trusted_config_ref {
            repo.load_trusted_gate_config(target)?
        } else {
            repo.load_effective_config_at_commit(Some(&commit_oid))?
        };
        let decl = cfg.checks.remove(name).ok_or_else(|| anyhow!("check '{name}' not defined in layr.toml or project config"))?;
        if decl.command.trim().is_empty() {
            bail!("check '{name}' has no command in the selected configuration");
        }
        if decl.compare_env.iter().flatten().any(|key| key.is_empty() || key.contains(['=', '\0'])) {
            bail!("check '{name}' contains an invalid compare_env name");
        }
        spec.command = vec!["sh".into(), "-c".into(), decl.command.clone()];
        spec.save_caches |= decl.save_caches;
        spec.on_peer = spec.on_peer.or_else(|| decl.peer.clone());
        declared_check = Some(decl);
    }

    if spec.command.is_empty() {
        bail!("no command provided (pass -- <cmd...> or --check <name>)");
    }

    if spec.preview.is_some() && spec.on_peer.is_some() {
        bail!("preview cannot run a remote check");
    }
    if (spec.work || spec.job.as_ref().is_some_and(|j| j.notify.is_some())) && spec.on_peer.is_some() {
        bail!("--work and --bg cannot run a remote check");
    }
    if let Some(ref remote_name) = spec.on_peer {
        // Peer saves are immediate. A remote check cannot join the local gate transaction.
        if gate.is_some() && spec.save_caches {
            eprintln!("warning: remote check on '{remote_name}' cannot publish caches with the local merge");
            spec.save_caches = false;
        }
        return run_on_remote_peer(repo, &commit_oid, remote_name, &spec);
    }

    run_local(repo, &commit_oid, &spec, declared_check.as_ref(), explicit_cmd_override, host, on_failure, gate, tracks_line, None)
}

#[allow(clippy::too_many_arguments)]
fn run_local(
    repo: &Repo,
    commit_oid: &str,
    spec: &RunSpec,
    declared_check: Option<&CheckDecl>,
    explicit_cmd_override: bool,
    host: Option<&dyn RunHost>,
    on_failure: Option<FailureHook<'_>>,
    gate: Option<&mut GateCaches>,
    tracks_line: bool,
    remote_layers: Option<&BTreeMap<String, String>>,
) -> Result<RunResult> {
    let publish = !spec.work && spec.preview.is_none();
    let line = spec.line_context.as_deref();
    let job = spec.job.as_deref();
    // A differential run supplies an already pinned subset. Never rescan
    // the live line to reconstruct a probe or switch HEAD between probes.
    let pinned = job.and_then(|j| j.work.get());
    let transient = pinned.is_some() && job.is_some_and(|j| j.transient);
    if let Some(input) = pinned
        && (!spec.work || input.layer_heads.get("main").map(String::as_str) != Some(commit_oid))
    {
        bail!("input_changed: comparison base moved");
    }
    let mut work = (spec.work && pinned.is_none())
        .then(|| repo.capture_work_tree(line.context("--work requires a line")?, commit_oid))
        .transpose()?;
    let frozen = pinned.or(work.as_ref());
    let run_id = job.map(|j| j.id.clone()).unwrap_or_else(|| format!("run-{}", uuid::Uuid::now_v7().simple()));
    if frozen.is_some_and(|w| w.dirty_paths.iter().any(|p| p == "layr.toml")) {
        bail!("--work requires a saved layr.toml so checks and caches use the same configuration");
    }
    let tree = match frozen {
        Some(w) => w.tree_id.clone(),
        None => repo.get_commit(commit_oid)?.context("missing run commit")?.tree_id,
    };
    let mut layer_heads = match frozen {
        Some(w) => w.layer_heads.clone(),
        None => collect_visible_private_heads(repo, spec.sandbox.no_private),
    };
    if let Some(ov) = remote_layers
        && !spec.sandbox.no_private
        && !ov.is_empty()
    {
        let keys = repo.layer_keys().unwrap_or_default();
        for (lname, oid) in ov {
            if lname == "main" {
                bail!("remote run cannot override 'main' via private layers");
            }
            let valid = keys.contains_key(lname)
                && repo.get_commit(oid)?.is_some_and(|c| c.layer == *lname)
                && repo.is_layer_head_readable(lname, oid);
            if !valid {
                bail!("requested private layer '{lname}' revision '{}' is unavailable on runner", short_oid(oid));
            }
            layer_heads.insert(lname.clone(), oid.clone());
        }
    }
    if spec.sandbox.no_private {
        layer_heads.clear();
    }
    layer_heads.insert("main".into(), commit_oid.into());
    let _revision = if frozen.is_none() { Some(repo.pin_run_input(tree.clone(), layer_heads.clone())?) } else { None };
    // A queued job may be cancelled before it ever acquires the machine lease.
    let work = if let Some(job) = job
        && let Some(mut input) = work.take()
    {
        input.layer_heads.clone_from(&layer_heads);
        job.work.set(input).map_err(|_| anyhow!("duplicate run input"))?;
        job.work.get()
    } else {
        pinned.or(work.as_ref())
    };
    if let Some(ready) = job.and_then(|j| j.notify) {
        ready(json!({"state":"queued", "id":run_id, "tree":tree, "commit_oid":commit_oid}));
    }
    let mut extra = layer_heads.clone();
    extra.remove("main");
    let check = declared_check.filter(|d| d.tools.is_some()).map(|d| (d, check_environment(repo, spec)));
    let can_reuse = publish
        && !spec.keep_workspace
        && !spec.save_caches
        && declared_check.is_none_or(|d| d.artifacts.is_empty() && d.metrics.is_none());
    let reuse = |fp: &Option<Fingerprints>| {
        if can_reuse && let (Some(name), Some(decl), Some(key)) = (&spec.check_name, declared_check, fp) {
            return try_reuse_unchanged_check(repo, commit_oid, name, decl, &spec.command, &key.strict);
        }
        Ok(None)
    };
    let finish = |mut result: RunResult, fp: Option<Fingerprints>| -> Result<RunResult> {
        if transient {
            return Ok(result);
        }
        let freshness = match line
            .filter(|_| tracks_line && !spec.sandbox.no_private)
            .map(|name| repo.matches_work_tree(name, &tree, &layer_heads))
        {
            Some(Ok(true)) => "current",
            Some(Ok(false)) => "stale",
            _ => "unknown",
        };
        let mode = match (result.skipped_unchanged, spec.lease) {
            (true, _) | (_, Disabled) => "none",
            (_, Exclusive) => "exclusive",
            _ => "shared",
        };
        result.run = Some(layr_api::RunInfo {
            id: run_id.clone(),
            tree: tree.clone(),
            kind: if spec.work {
                "work"
            } else if spec.preview.is_some() {
                "preview"
            } else {
                "commit"
            }
            .into(),
            snapshot: blake3::hash(&to_vec(&(&tree, &layer_heads))?).to_hex().to_string(),
            lease: mode.into(),
            freshness: freshness.into(),
            comparison_fingerprint: fp.as_ref().and_then(|f| f.comparison.clone()),
            fingerprint: fp.map(|f| f.strict),
            cache_save_skipped: !publish && spec.save_caches,
        });
        Ok(result)
    };
    // A clean checkout can supply the same project-local versions before we pay for
    // a lease or materialize caches. Otherwise resolve tools in the frozen workspace.
    if can_reuse
        && let Some((decl, env)) = &check
        && !decl.inputs.is_empty()
    {
        let clean = OnceCell::new();
        let fp = check_fingerprint(spec, decl, &extra, env, |bin| {
            let name = line?;
            if spec.sandbox.enabled || !*clean.get_or_init(|| repo.matches_work_tree(name, &tree, &layer_heads).unwrap_or(false))
            {
                return None;
            }
            #[expect(clippy::disallowed_methods)]
            let mut probe = layr_objects::fsutil::user_exec_cmd(bin);
            probe.current_dir(repo.get_line(name).ok()??.path);
            Some(probe)
        });
        if let Some(hit) = reuse(&fp)? {
            return finish(hit, fp);
        }
    }
    let lease = MachineLease::acquire_for(&repo.home, spec.lease, env::var(LEASE_TICKET_ENV).ok().as_deref(), job)?;

    // Keep every ephemeral path (including managed links) under the same
    // physical root. The failure snapshot verifies exact link targets.
    let mut canon_repo = repo.clone();
    canon_repo.project_dir = layr_objects::fsutil::strip_win_verbatim(&repo.project_dir.canonicalize()?).into_owned();
    let repo = &canon_repo;
    let runs_dir = repo.project_dir.join("runs");
    fs::create_dir_all(&runs_dir)?;
    let run_lock_path = runs_dir.join(format!(".{run_id}.lock"));
    let run_lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&run_lock_path)?;
    run_lock.try_lock().with_context(|| format!("acquire per-run lock {}", run_lock_path.display()))?;
    let run_root = runs_dir.join(&run_id);
    fs::create_dir(&run_root)?;
    let mut guard = DropGuard::new((None::<&dyn RunHost>, false), |(mounted, keep)| {
        if !keep && mounted.is_none_or(|host| host.unmount(repo, &run_id)) {
            let _ = fs::remove_dir_all(&run_root);
            for dir in ["caches", "vfs-state"] {
                let _ = fs::remove_dir_all(repo.project_dir.join(dir).join(&run_id));
            }
            let _ = fs::remove_dir_all(repo.project_dir.join("git").join(format!("{run_id}.git")));
        }
        let _ = fs::remove_file(&run_lock_path);
    });

    let ephemeral_line = LineRecord {
        name: run_id.clone(),
        path: run_root.to_string_lossy().to_string(),
        mount_kind: "ephemeral".to_string(),
        layer_heads: layer_heads.clone(),
        change_id: new_change_id(),
        dirty_paths: work.as_ref().map_or_default(|w| w.dirty_paths.clone()),
        created_at: now_unix(),
        ..Default::default()
    };
    let mut effective_sandbox = spec.sandbox.clone();
    #[cfg(unix)]
    let mut mount_dev = None;
    let mut cold_caches = BTreeSet::new();
    let mut warn_restore = |report: &MaterializeReport| {
        if let Some(reason) = &report.diagnostic {
            cache_warning(job, format!("cache '{}': {reason}", report.cache_name));
        }
        if !report.warm_hit && !report.preserved {
            cold_caches.insert(report.cache_name.clone());
        }
    };
    // Slots belong to the line instance the input was captured from, even after a queue wait.
    let mut slots = line
        .filter(|_| spec.work && spec.preview.is_none() && !transient && !spec.isolate_work_cache)
        .zip(work.and_then(|w| w.storage_key.clone()))
        .map(|(line, storage_key)| WorkSlots {
            storage_key,
            line: line.to_owned(),
            no_private: spec.sandbox.no_private,
            dirty: ephemeral_line.dirty_paths.iter().cloned().collect(),
        });
    let materialized_caches = if let Some(host) = host {
        let git = repo.project_dir.join("git").join(format!("{run_id}.git"));
        let state = repo.project_dir.join("vfs-state").join(&run_id);
        for dir in [&git, &state] {
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(dir)?;
        }
        repo.sync_workspace_git(&git, &git, "main", Some(commit_oid))?;
        let mut warm = prepare_fuse_caches(repo, &run_id, &run_root, Some(commit_oid), now_unix(), &[], None)?;
        warm.managed_links.insert(".git".into(), git.to_string_lossy().into_owned());
        effective_sandbox.extra_rw_paths.push(git);
        effective_sandbox.extra_ro_paths.extend([repo.git_objects_dir(), repo.git_packs_dir()]);
        guard.0 = Some(host);
        let mounted = host.mount(repo, &ephemeral_line, &mut warm);
        #[cfg(unix)]
        if mounted.is_err()
            && host.changes(repo, &run_id, "0").is_none()
            && run_root.metadata()?.dev() == runs_dir.metadata()?.dev()
        {
            guard.0 = None;
        }
        mounted?;
        #[cfg(unix)]
        {
            let dev = run_root.metadata()?.dev();
            if dev == runs_dir.metadata()?.dev() {
                bail!("FUSE mount '{run_id}' did not attach a distinct kernel mount");
            }
            mount_dev = Some(dev);
        }
        if let Some(input) = work {
            repo.apply_work_tree(&ephemeral_line, input)?;
            warm.bump_paths.extend(input.dirty_paths.iter().cloned());
        }
        warm.finish_mount(repo, &run_id, &run_root, Some(commit_oid), slots.as_mut())?;
        for report in &warm.reports {
            warn_restore(report);
        }
        let origin = |name: &str| warm.reports.iter().find(|r| r.cache_name == name).and_then(|r| r.origin.clone());
        warm.cache_dirs.iter().map(|(name, decl, dir)| (name.clone(), decl.clone(), dir.clone(), origin(name))).collect()
    } else {
        repo.materialize_fresh_line_layers(&ephemeral_line)?;
        repo.sync_workspace_git(&run_root, &run_root.join(".git"), "main", Some(commit_oid))?;
        if let Some(input) = work {
            repo.apply_work_tree(&ephemeral_line, input)?;
        }
        let (mut decls, mut reports) = (vec![], vec![]);
        let config = match &spec.preview {
            Some(target) => repo.load_effective_config_at_commit(Some(target))?,
            None => repo.load_effective_config(Some(&run_root))?,
        };
        let mut batch = RestoreBatch::for_snapshot(&ephemeral_line);
        for (name, decl) in restore_order(config.caches) {
            let staged = gate.as_ref().map_or(&[][..], |g| g.entries.as_slice());
            let mut report = CacheManager::restore_slot_or(
                repo,
                slots.as_ref(),
                &ephemeral_line.name,
                &name,
                &decl,
                commit_oid,
                &run_root,
                &mut batch,
                |batch| CacheManager::restore_for_batch_with_platform(repo, &ephemeral_line, &name, &decl, None, staged, batch),
            )?;
            batch.include(&decl, &mut report)?;
            warn_restore(&report);
            decls.push((name, decl));
            reports.push(report);
        }
        if let Some(slots) = slots.as_mut() {
            slots.absorb(&batch);
        }
        // Staging compares against the evidence the restore installed, once every source time is final.
        batch.finish(&run_root, &mut reports)?;
        decls.into_iter().zip(reports).map(|((name, decl), r)| (name, decl, r.native_dir, r.origin)).collect::<Vec<_>>()
    };

    // Directory-only ignore rules miss symlinks. Scope literal exclusions to this run's Git dir.
    let run_git_dir =
        if host.is_some() { repo.project_dir.join("git").join(format!("{run_id}.git")) } else { run_root.join(".git") };
    let cache_paths: Vec<_> = materialized_caches.iter().map(|(_, d, _, _)| d.path.as_str()).collect();
    sync_git_info_exclude(&run_git_dir, &cache_paths)?;

    let may_publish = spec.save_caches && (publish || (spec.preview.is_some() && gate.is_some()));
    let slot_scan = slots.is_some()
        && !spec.keep_workspace
        && materialized_caches.iter().any(|(_, decl, _, _)| work_slot_eligible(&decl.adapter));

    let started = Instant::now();
    if effective_sandbox.enabled {
        // Allow writes into materialized native cache directories linked into the workspace
        for (_, _, native_dir, _) in &materialized_caches {
            effective_sandbox.extra_rw_paths.push(native_dir.clone());
        }
        // Deny reads of sibling working lines inside this project
        let lines_dir = repo.project_dir.join("lines");
        if lines_dir.exists() {
            effective_sandbox.deny_read_paths.push(lines_dir);
        }
    }
    // Tool resolution can depend on project files. Probe in the exact workspace and
    // sandbox used for execution, including when a long-lived MCP client changes PATH.
    let fp = check.as_ref().and_then(|(decl, env)| {
        check_fingerprint(spec, decl, &extra, env, |bin| {
            let mut probe = build_sandboxed_command(bin, &[], &run_root, &repo.home, &effective_sandbox).ok()?;
            probe.current_dir(&run_root);
            Some(probe)
        })
    });
    if let Some(hit) = reuse(&fp)? {
        return finish(hit, fp);
    }
    if fp.is_none()
        && let Some((decl, _)) = &check
    {
        cache_warning(
            job,
            format!(
                "toolchain_unavailable: cannot verify declared tools [{}]",
                decl.tools.as_deref().unwrap_or_default().join(", ")
            ),
        );
    }
    let mut cmd = build_sandboxed_command(&spec.command[0], &spec.command[1..], &run_root, &repo.home, &effective_sandbox)?;
    cmd.current_dir(&run_root);
    if let Some((_, env)) = &check {
        cmd.env_clear().envs(env);
    } else {
        cmd.env("LAYR_COMMIT", commit_oid).env("LAYR_RUN_ID", &run_id).envs(&spec.env);
    }
    if let Some(tid) = lease.ticket_id() {
        cmd.env(LEASE_TICKET_ENV, tid);
    }
    let outputs = job.zip(declared_check).filter(|_| !transient);
    if let Some((job, decl)) = outputs {
        job.prepare_outputs(&run_root, decl);
    }
    let cutoff = now_unix().saturating_sub(1);
    let run_start = layr_objects::fsutil::fs_clock_marker(&run_root).or(Some((cutoff, 0)));
    let (exit_code, stdout, stderr) = if let Some(job) = job {
        (job.execute(&mut cmd)?, String::new(), String::new())
    } else {
        let output = cmd.output().with_context(|| format!("execute {:?}", spec.command))?;
        (exit_code(output.status), lossy(&output.stdout).into_owned(), lossy(&output.stderr).into_owned())
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    // Refuse to publish results from a detached or replaced mount.
    if let Some(host) = host {
        #[cfg(unix)]
        if run_root.metadata().ok().map(|m| m.dev()) != mount_dev {
            bail!("FUSE mount '{run_id}' changed during execution");
        }
        if host.changes(repo, &run_id, "0").is_none() {
            bail!("FUSE mount '{run_id}' detached during execution");
        }
    }
    if exit_code != 0
        && let Some(hook) = on_failure
    {
        // Use the mounts prepared before execution, even if the command edited layr.toml.
        let mut managed: BTreeMap<_, _> =
            materialized_caches.iter().map(|(_, decl, dir, _)| (run_root.join(&decl.path), (dir.clone(), cutoff))).collect();
        if host.is_some() {
            managed.insert(run_root.join(".git"), (repo.project_dir.join("git").join(format!("{run_id}.git")), 0));
        }
        hook(&run_root, spec, exit_code, &managed);
    }

    let will_save_caches = exit_code == 0 && may_publish && !materialized_caches.is_empty();
    let mut work_slots_saved = 0usize;
    if let Some(slots) = &mut slots
        && slot_scan
    {
        for (name, decl, dir, origin) in &materialized_caches {
            if CacheManager::save_work_slot(
                repo,
                slots,
                commit_oid,
                name,
                decl,
                dir,
                &run_root,
                exit_code,
                origin.as_ref(),
                run_start,
            )
            .unwrap_or(false)
            {
                work_slots_saved += 1;
            }
        }
    }

    let (mut saved_caches, mut skipped_caches) = (vec![], vec![]);
    let mut cache_failed = false;
    // A preview can stage inputs for the next check but never publishes a root.
    if will_save_caches {
        let protected = gate.is_some();
        let save = || -> Result<()> {
            let _barrier = repo.pool.lock_gc_shared()?;
            let (mut entries, mut checks, mut failed) = (vec![], InstallChecks::default(), None);
            for (name, decl, _, origin) in &materialized_caches {
                // Save what the declared path holds now: the command may have replaced the managed
                // link with a directory of its own (`npm ci` does).
                let staged = CacheManager::declared_dir(repo, &run_root, Some(&run_id), name, decl).and_then(|dir| {
                    if !dir.try_exists()? {
                        return Ok(None);
                    }
                    if layr_cache::adapter_evidence(&decl.adapter) == layr_cache::Evidence::None
                        && dir_is_empty(&decl.adapter, &dir)
                    {
                        return Ok(Some((dir, None)));
                    }
                    CacheManager::stage_cache(
                        repo,
                        commit_oid,
                        name,
                        &dir,
                        &decl.adapter,
                        &PlatformKey::for_workspace(&decl.adapter, &run_root),
                        Some(&run_root),
                        Some(Path::new(&decl.path)),
                        origin.as_ref(),
                        run_start,
                        &mut checks,
                    )
                    .map(|out| Some((dir, Some(out))))
                });
                match staged {
                    Ok(Some((_, None))) => {}
                    Ok(Some((dir, Some(SaveOutcome::Published(rec))))) => {
                        if rec.bytes > 0 || !dir_is_empty(&decl.adapter, &dir) {
                            entries.push(rec);
                        }
                    }
                    Ok(Some((_, Some(SaveOutcome::Skipped(skip))))) => {
                        let detail = skip.detail.as_deref().map_or_default(|d| format!(" ({d})"));
                        cache_warning(
                            job,
                            format!(
                                "cache '{}' not saved for {}: {}{detail}",
                                skip.cache_name,
                                short_oid(commit_oid),
                                skip.reason,
                            ),
                        );
                        skipped_caches.push(skip);
                    }
                    Ok(None) => cache_warning(job, format!("cache '{name}' not saved: the command left no {}", decl.path)),
                    Err(err) => {
                        if let Some(prev) = failed.replace(err.context(format!("cache '{name}'"))) {
                            cache_warning(job, format!("cache save failed: {prev:#}"));
                        }
                    }
                }
            }
            // One cache's error keeps the others' entries.
            if let Some(gate) = gate {
                gate.stage(repo, entries)?;
            } else {
                CacheManager::record_entries(repo, &entries)?;
                saved_caches = entries;
            }
            failed.map_or(Ok(()), Err)
        };
        if let Err(err) = save() {
            if protected {
                return Err(err.context("check passed, but staging its caches failed"));
            }
            cache_failed = true;
            cache_warning(job, format!("cache save failed: {err:#}"));
        }
    } else if exit_code == 0
        && !spec.save_caches
        && publish
        && let Some(check_name) = &spec.check_name
        && declared_check.is_some()
    {
        let discarded: Vec<_> = materialized_caches
            .iter()
            .filter_map(|(name, decl, _, _)| {
                (cold_caches.contains(name)
                    && layr_cache::adapter_evidence(&decl.adapter) != layr_cache::Evidence::None
                    && CacheManager::declared_dir(repo, &run_root, Some(&run_id), name, decl)
                        .is_ok_and(|dir| dir.exists() && !dir_is_empty(&decl.adapter, &dir)))
                .then_some(name.as_str())
            })
            .collect();
        if !discarded.is_empty() {
            cache_warning(
                job,
                format!(
                    "cold cache(s) [{}] populated during check '{check_name}' but not saved (save_caches = false); seed once with --save-caches",
                    discarded.join(", ")
                ),
            );
        }
    }

    // Record signed `Attachment(kind="check")` if this was a named check
    let mut check_attachment_id = None;
    if publish && let Some(ref check_name) = spec.check_name {
        let _barrier = repo.pool.lock_gc_shared()?;
        let log_blob = match job {
            Some(job) => job.store(repo),
            None => Some(repo.pool.put_blob(combined_log(&stdout, &stderr).as_bytes())?),
        };
        let mut payload = json!({
            "check": check_name, "exit_code": exit_code, "duration_ms": duration_ms,
            "command": spec.command, "os": OS, "arch": ARCH,
        });
        if host.is_some() {
            payload["vfs"] = "linux-fuse3".into();
        }
        if let Some(fp) = &fp {
            payload["check_fingerprint"] = fp.strict.as_str().into();
        }
        if explicit_cmd_override {
            payload["explicit_override"] = true.into();
        }
        check_attachment_id = Some(
            attach_with_blobs(repo, "commit", commit_oid, AttachmentKind::Check, payload, log_blob.into_iter().collect())?.id,
        );
    }

    if let Some((job, decl)) = outputs
        && let Err(e) = job.collect(repo, &run_root, Some(commit_oid), decl, lease.capacity())
    {
        eprintln!("warning: cannot collect run outputs: {e:#}");
    }
    let workspace_path = if spec.keep_workspace {
        fs::write(runs_dir.join(format!(".{run_id}.keep")), b"1")?;
        guard.1 = true;
        Some(run_root.to_string_lossy().into_owned())
    } else {
        None
    };

    let mut result = finish(
        RunResult {
            commit_oid: commit_oid.to_string(),
            exit_code,
            stdout,
            stderr,
            duration_ms,
            runner_peer: repo.global_cfg.peer.id.clone(),
            workspace_path,
            check_attachment_id,
            saved_caches,
            skipped_caches,
            work_slots_saved,
            ..Default::default()
        },
        fp,
    )?;
    if cache_failed && let Some(info) = &mut result.run {
        info.cache_save_skipped = true;
    }
    Ok(result)
}

fn cache_warning(job: Option<&Job>, message: String) {
    if job.is_none_or(|j| j.relay.is_some()) {
        eprintln!("warning: {message}");
    }
    if let Some(job) = job {
        job.cache_warnings.lock().unwrap().push(message);
    }
}

const DEFAULT_REMOTE_RUN_TIMEOUT_SECS: u64 = 3600;

fn remote_run_timeout() -> Duration {
    let secs = env::var("LAYR_REMOTE_RUN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_REMOTE_RUN_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn run_on_remote_peer(repo: &Repo, commit_oid: &str, remote_name: &str, spec: &RunSpec) -> Result<RunResult> {
    if spec.sandbox.enabled || spec.sandbox.no_private || spec.sandbox.no_network || spec.lease != LeaseMode::default() {
        bail!(
            "remote execution (`--on {remote_name}`) does not support --sandbox, --no-net, --no-private, --exclusive, or --slots; run locally or omit unsupported isolation flags"
        );
    }
    let (cfg, remote_cfg) = resolve_remote_policy(repo, remote_name)?;
    let base_url = match RemoteTransport::parse(&remote_cfg.url)? {
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => base_url,
        other => bail!("remote '{remote_name}' ({other:?}) does not support `layr run --on`"),
    };
    let allowed = compute_allowed_layers(&remote_cfg, None);
    let mut layers = collect_visible_private_heads(repo, false);
    layers.retain(|l, _| allowed.contains("*") || allowed.contains(l));
    let mut extra_roots = vec![commit_oid.to_string()];
    extra_roots.extend(layers.values().cloned());
    let _ = sync_push_with_options(
        repo,
        remote_name,
        PushOptions { include_caches: Some(false), extra_roots: &extra_roots, commits_only: true, ..Default::default() },
    )?;
    let client = PeerClient::new_with_timeout(base_url, cfg.peer, remote_run_timeout())?.with_bearer_token(remote_cfg.auth_token);
    let resp = client.remote_run_blocking(
        &repo.project,
        &RemoteRunRequest {
            project: repo.project.clone(),
            commit_oid: commit_oid.to_string(),
            layers,
            command: spec.command.clone(),
            check_name: spec.check_name.clone(),
            env: spec.env.clone(),
            save_caches: spec.save_caches,
            requester_peer_id: Some(repo.global_cfg.peer.id.clone()),
        },
    )?;
    let mut check_attachment_id = None;
    if let Some(att) = resp.check_attachment {
        check_attachment_id = Some(att.id.clone());
        repo.db.write(|tx| {
            att.insert_ignore_tx(tx)?;
            Ok(())
        })?;
    }

    let import = || -> Result<Vec<CacheEntryRecord>> {
        if !spec.save_caches || resp.exit_code != 0 {
            return Ok(vec![]);
        }
        if resp.updated_caches.iter().any(|ce| ce.commit_oid != commit_oid) {
            bail!("remote cache belongs to another commit");
        }
        CacheManager::record_entries(repo, &resp.updated_caches)?;
        Ok(resp.updated_caches)
    };
    let saved_caches = import().unwrap_or_else(|err| {
        cache_warning(spec.job.as_deref(), format!("cache save failed: {err:#}"));
        vec![]
    });

    Ok(RunResult {
        commit_oid: commit_oid.to_string(),
        exit_code: resp.exit_code,
        stdout: resp.stdout,
        stderr: resp.stderr,
        duration_ms: resp.duration_ms,
        runner_peer: resp.runner_peer_id,
        check_attachment_id,
        saved_caches,
        skipped_caches: resp.skipped_caches,
        ..Default::default()
    })
}

/// Build the `RemoteRunHandler` callback injected into `layr-net`'s `PeerServer`
/// so any `layr peer serve` node handles `layr run --on <peer>` requests!
pub fn build_remote_run_handler(home: PathBuf) -> RemoteRunHandler {
    Arc::new(move |req: RemoteRunRequest| -> Result<RemoteRunResponse> {
        let repo = Repo::open(&home, &req.project).or_else(|_| Repo::init(&home, &req.project))?;
        let mut clean_env = req.env.clone();
        clean_env.remove(LEASE_TICKET_ENV);
        let spec = RunSpec {
            rev: req.commit_oid.clone(),
            command: req.command.clone(),
            check_name: req.check_name.clone(),
            save_caches: req.save_caches,
            env: clean_env,
            ..Default::default()
        };
        let res = run_local(&repo, &req.commit_oid, &spec, None, false, None, None, None, false, Some(&req.layers))?;
        let check_attachment = match &res.check_attachment_id {
            None => None,
            Some(id) => repo.db.query_opt(
                &format!("SELECT {} FROM attachments WHERE id = ?1", NetAttachmentRecord::SELECT_COLS),
                params![id],
                NetAttachmentRecord::from_row,
            )?,
        };
        Ok(RemoteRunResponse {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            duration_ms: res.duration_ms,
            runner_peer_id: res.runner_peer,
            check_attachment,
            updated_caches: res.saved_caches,
            skipped_caches: res.skipped_caches,
        })
    })
}

/// Preserve abnormal termination for both streaming jobs and captured output.
fn exit_code(status: process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(128)
}

/// Thin binary-search `bisect` driver built directly on top of `Workspace::run` (ADR-0007).
pub fn bisect(repo: &Repo, good_rev: &str, bad_rev: &str, command: Vec<String>, on_peer: Option<String>) -> Result<BisectResult> {
    bisect_with_host(repo, good_rev, bad_rev, command, on_peer, None)
}

pub fn bisect_with_host(
    repo: &Repo,
    good_rev: &str,
    bad_rev: &str,
    command: Vec<String>,
    on_peer: Option<String>,
    host: Option<&dyn RunHost>,
) -> Result<BisectResult> {
    let resolve = |what: &str, rev: &str| {
        repo.resolve_single_rev(None, "main", rev)?.ok_or_else(|| anyhow!("cannot resolve {what} rev '{rev}'"))
    };
    let (good_oid, bad_oid) = (resolve("good", good_rev)?, resolve("bad", bad_rev)?);
    if good_oid == bad_oid {
        bail!("bisect needs distinct good and bad revisions");
    }

    // Collect first-parent chain from good..bad (oldest -> newest)
    let mut chain = vec![];
    let mut cur = Some(bad_oid.clone());
    while let Some(oid) = cur {
        chain.push(oid.clone());
        if oid == good_oid {
            break;
        }
        cur = repo.get_commit(&oid)?.and_then(|c| c.parents.into_iter().next());
    }
    chain.reverse();
    if chain.first().map(|s| s.as_str()) != Some(good_oid.as_str()) {
        bail!("good rev '{good_rev}' is not a first-parent ancestor of bad rev '{bad_rev}'");
    }

    enum Probe {
        Good,
        Bad,
        Skip,
    }
    use Probe::*;
    let mut tested = vec![];
    let mut verified = false;
    let mut probe = |i: usize| -> Result<Probe> {
        let mut run = |oid: &str| -> Result<i32> {
            let code = run_with_host(
                repo,
                RunSpec { rev: oid.to_owned(), command: command.clone(), on_peer: on_peer.clone(), ..Default::default() },
                host,
                None,
            )?
            .exit_code;
            if !(0..128).contains(&code) {
                bail!("bisect aborted at {oid} (exit {code})");
            }
            tested.push((oid.to_owned(), code));
            Ok(code)
        };
        match run(&chain[i])? {
            0 => {
                verified = true;
                Ok(Good)
            }
            125 => Ok(Skip),
            // Skipped revisions give no evidence that the command can run.
            126 | 127 if !verified => {
                if let code @ (126 | 127) = run(&good_oid)? {
                    bail!("bisect aborted: good revision returned exit {code}");
                }
                verified = true;
                Ok(Bad)
            }
            _ => Ok(Bad),
        }
    };
    let mut lo = 0;
    let mut hi = chain.len() - 1;
    let mut skipped = HashSet::new();
    while lo + 1 < hi {
        let target = lo + (hi - lo) / 2;
        let Some(mid) = ((lo + 1)..hi).filter(|i| !skipped.contains(i)).min_by_key(|i| i.abs_diff(target)) else {
            break;
        };
        match probe(mid)? {
            Good => lo = mid,
            Bad => hi = mid,
            Skip => {
                skipped.insert(mid);
            }
        }
    }
    // A midpoint already confirmed any earlier upper bound.
    if hi == chain.len() - 1 {
        match probe(hi)? {
            Good => bail!("bad rev '{bad_rev}' passed the check (exit 0); nothing to bisect"),
            Skip => bail!("bad rev '{bad_rev}' was skipped (exit 125); cannot confirm first bad commit"),
            Bad => {}
        }
    }
    if lo + 1 < hi {
        let candidates = chain[lo + 1..=hi].iter().map(|id| short_oid(id)).collect::<Vec<_>>();
        bail!(
            "bisect inconclusive: only skipped (exit 125) commits remain; first bad commit could be any of: {}",
            candidates.join(", ")
        );
    }
    Ok(BisectResult { first_bad_oid: chain[hi].clone(), steps: tested.len(), tested })
}

fn create_queue_temp_line<'a>(repo: &'a Repo, name: String, rev: &str) -> Result<DropGuard<String, impl FnOnce(String) + 'a>> {
    let locks_dir = repo.project_dir.join("locks");
    fs::create_dir_all(&locks_dir)?;
    let marker = locks_dir.join(format!(".owned-line-{name}"));
    fs::write(&marker, b"")?;
    if let Err(e) = repo.line_new(&name, Some(rev), None) {
        let _ = fs::remove_file(&marker);
        return Err(e);
    }
    Ok(DropGuard::new(name, move |name| {
        let _ = repo.line_delete(&name, true);
        let _ = repo.sweep_trash();
        let _ = fs::remove_file(&marker);
    }))
}

fn acquire_queue_drain_lock_and_sweep(repo: &Repo) -> Result<fs::File> {
    let lock_dir = repo.project_dir.join("locks");
    fs::create_dir_all(&lock_dir)?;
    let lock_file =
        fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(lock_dir.join("queue-drain.lock"))?;
    lock_file.lock()?;
    // Sweep ONLY temporary lines explicitly marked as queue-owned by a previous crashed drain.
    if let Ok(rd) = fs::read_dir(&lock_dir) {
        let mut cleaned = false;
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if let Some(line_name) = s.strip_prefix(".owned-line-") {
                let _ = repo.line_delete(line_name, true);
                let _ = fs::remove_file(entry.path());
                cleaned = true;
            }
        }
        if cleaned {
            let _ = repo.sweep_trash();
        }
    }
    Ok(lock_file)
}

/// Drain one change at a time using the normal execution lease.
pub fn drain_merge_queue(repo: &Repo) -> Result<Vec<QueueDrainOutcome>> {
    drain_queue(repo, None)
}

/// Configuration for speculative parallel merge queue draining.
#[derive(Clone, Debug)]
pub struct SpeculativeQueueOptions {
    /// Maximum number of cumulative changes tested in parallel.
    pub max_parallel: usize,
    /// Optional LAN peers to distribute speculative check runs across (round-robin).
    pub peers: Vec<String>,
}

impl Default for SpeculativeQueueOptions {
    fn default() -> Self {
        Self { max_parallel: 4, peers: vec![] }
    }
}

/// Check cumulative candidates in parallel and land their contiguous green prefix.
pub fn drain_merge_queue_speculative(repo: &Repo, opts: SpeculativeQueueOptions) -> Result<Vec<QueueDrainOutcome>> {
    drain_queue(repo, Some(opts))
}

fn blocked(ch: &layr_collab::ChangeRecord, oid: Option<&str>, reason: String) -> QueueDrainOutcome {
    QueueDrainOutcome {
        change_id: ch.id.clone(),
        result_oid: oid.map(str::to_owned),
        reason,
        merged: false,
        warm_caches_attached: 0,
        union_merged: vec![],
    }
}

struct QueueCandidate {
    change: layr_collab::ChangeRecord,
    base: Option<String>,
    oid: String,
    union_merged: Vec<UnionMerge>,
}

enum Checks {
    Passed(GateCaches),
    Failed(String),
}

impl QueueCandidate {
    fn check(&self, repo: &Repo, checks: &[String], spec: RunSpec, speculative: bool) -> Result<Checks> {
        let mut caches = GateCaches::default();
        for name in checks {
            let result = caches.run(
                repo,
                RunSpec {
                    rev: self.oid.clone(),
                    trusted_config_ref: Some(self.change.target_ref.clone()),
                    check_name: Some(name.clone()),
                    save_caches: true,
                    ..spec.clone()
                },
            )?;
            let code = result.exit_code;
            if code != 0 {
                return Ok(Checks::Failed(if speculative {
                    format!("speculative check '{name}' failed (exit {code})")
                } else {
                    format!("check '{name}' exited {code}")
                }));
            }
        }
        // A speculative worker verifies the gate on its own view of the target as well.
        if speculative {
            let missing = self.missing(repo)?;
            if !missing.is_empty() {
                return Ok(Checks::Failed(format!("gate unsatisfied: {}", missing.join(", "))));
            }
        }
        Ok(Checks::Passed(caches))
    }

    fn missing(&self, repo: &Repo) -> Result<Vec<String>> {
        check_merge_gate(repo, &self.change.target_ref, &self.oid, Some(&self.change.id))
    }

    fn land(&self, repo: &Repo, caches: &[WarmCacheAttach], speculative: bool) -> Result<QueueDrainOutcome> {
        let ch = &self.change;
        let commit = repo.get_commit(&self.oid)?.with_context(|| format!("missing candidate commit {}", self.oid))?;
        if let Err(err) = atomic_merge_with_warm_cache_cas(repo, ch, &commit, Some(self.base.as_deref()), caches) {
            let msg = err.to_string();
            if msg.contains("no longer queued") {
                return Ok(blocked(ch, None, format!("land skipped: {msg}")));
            }
            if msg.contains("refusing ") || msg.contains("is immutable") || msg.contains("cannot change existing layer") {
                reopen_if_queued(repo, ch)?;
                return Ok(blocked(ch, Some(&self.oid), msg));
            }
            return Err(err);
        }
        let prefix = if speculative { "speculatively verified & " } else { "" };
        Ok(QueueDrainOutcome {
            change_id: ch.id.clone(),
            result_oid: Some(self.oid.clone()),
            merged: true,
            warm_caches_attached: caches.len(),
            reason: format!("{prefix}merged atomically with warm caches"),
            union_merged: self.union_merged.clone(),
        })
    }
}

fn check_wave(repo: &Repo, wave: &[QueueCandidate], checks: &[String], opts: &SpeculativeQueueOptions) -> Vec<Result<Checks>> {
    thread::scope(|scope| {
        let mut workers = Vec::with_capacity(wave.len());
        let mut peers = opts.peers.iter().cycle();
        for candidate in wave {
            let on_peer = peers.next().cloned();
            let lease = if on_peer.is_some() { LeaseMode::default() } else { Shared { slots: Some(opts.max_parallel.max(1)) } };
            workers.push(scope.spawn(move || {
                let worker = Repo::open(&repo.home, &repo.project)?;
                candidate.check(&worker, checks, RunSpec { on_peer, lease, ..Default::default() }, true)
            }));
        }
        // Join in FIFO order regardless of the order the workers finish.
        workers.into_iter().map(|w| w.join().unwrap_or_else(|_| Err(anyhow!("worker panicked")))).collect()
    })
}

fn drain_queue(repo: &Repo, options: Option<SpeculativeQueueOptions>) -> Result<Vec<QueueDrainOutcome>> {
    let _drain_lock = acquire_queue_drain_lock_and_sweep(repo)?;
    let speculative = options.is_some();
    let width = options.as_ref().map_or(1, |o| o.max_parallel.max(1));
    let mut pending = VecDeque::from(list_changes(repo, Some(ChangeStatus::Queued))?);
    let mut outcomes = vec![];

    while let Some(first) = pending.front() {
        let target = first.target_ref.clone();
        let size = pending.iter().take(width).take_while(|ch| ch.target_ref == target).count();
        let mut base = repo.get_ref("main", &target)?.map(|r| r.target_oid);
        let mut wave = Vec::with_capacity(size);
        let mut local_line = None;
        for _ in 0..size {
            let ch = pending.pop_front().unwrap();
            let missing = check_non_check_gate(repo, &target, Some(&ch.id))?;
            if !missing.is_empty() {
                outcomes.push(blocked(&ch, None, format!("gate unsatisfied: {}", missing.join(", "))));
                continue;
            }

            let result = if let Some(exp) = &ch.expected_target_oid
                && base.as_ref() != Some(exp)
            {
                let what = if speculative { "wave base".into() } else { format!("current '{target}'") };
                let actual = base.as_deref().unwrap_or("<missing>");
                Err(format!("expected target OID {exp} does not match {what} ({actual}); target untouched"))
            } else {
                let prefix = if speculative { "_spec" } else { "_queue" };
                let name = format!("{prefix}-{}", uuid::Uuid::now_v7().simple());
                let line = create_queue_temp_line(repo, name, &ch.head_oid)?;
                let action = if speculative { "speculative rebase" } else { "rebase" };
                let conflict_free = |bases: &[&str], head: &str| match repo.first_conflicted_in_range(bases, head) {
                    Ok(None) => Ok(()),
                    Ok(Some(bad)) => Err(format!("conflicted commit {} in landed range", short_oid(&bad))),
                    Err(e) => Err(format!("conflict-range check failed: {e}")),
                };
                let result = match &base {
                    None => conflict_free(&[], &ch.head_oid).map(|()| (ch.head_oid.clone(), vec![])),
                    Some(oid) => match repo.rebase(&line, oid) {
                        Ok(rb) if !rb.has_conflicts => {
                            conflict_free(&[oid.as_str()], &rb.commit_oid).map(|()| (rb.commit_oid, rb.union_merged))
                        }
                        Ok(rb) => Err(format!("{action} conflict in {:?}", rb.conflicted_paths)),
                        Err(e) => Err(format!("{action} failed: {e}")),
                    },
                };
                if !speculative && result.is_ok() {
                    local_line = Some(line);
                }
                result
            };
            match result {
                Ok((oid, union_merged)) => {
                    let previous = base.replace(oid.clone());
                    wave.push(QueueCandidate { change: ch, base: previous, oid, union_merged });
                }
                Err(reason) => {
                    // A tentative base may not land. Retry this change after resolving the prefix.
                    if wave.is_empty() {
                        reopen_if_queued(repo, &ch)?;
                        outcomes.push(blocked(&ch, None, reason));
                    } else {
                        pending.push_front(ch);
                    }
                    break;
                }
            }
        }

        if wave.is_empty() {
            continue;
        }
        let checks = repo.get_protection(&target)?.map_or_default(|p| p.checks);
        let results = match &options {
            Some(opts) => check_wave(repo, &wave, &checks, opts),
            None => {
                let spec = RunSpec { line_context: local_line.as_deref().cloned(), ..Default::default() };
                vec![wave[0].check(repo, &checks, spec, false)]
            }
        };
        drop(local_line);

        let mut consumed = 0;
        for (candidate, result) in wave.iter().zip(results) {
            let ch = &candidate.change;
            let checked = match result {
                Err(e) if speculative => Checks::Failed(format!("speculative runner error: {e}")),
                other => other?,
            };
            let outcome = match checked {
                Checks::Failed(reason) => {
                    reopen_if_queued(repo, ch)?;
                    blocked(ch, Some(&candidate.oid), reason)
                }
                Checks::Passed(caches) => {
                    // A previous landing can change the trusted policy. Retest the affected suffix.
                    let missing = candidate.missing(repo)?;
                    if missing.is_empty() {
                        candidate.land(repo, &caches.roots(), speculative)?
                    } else {
                        if consumed > 0 {
                            break;
                        }
                        if speculative {
                            reopen_if_queued(repo, ch)?;
                        }
                        let gate = if speculative { "gate unsatisfied on live target" } else { "gate unsatisfied" };
                        blocked(ch, Some(&candidate.oid), format!("{gate}: {}", missing.join(", ")))
                    }
                }
            };
            consumed += 1;
            let merged = outcome.merged;
            outcomes.push(outcome);
            if !merged {
                break;
            }
        }
        for candidate in wave.into_iter().skip(consumed).rev() {
            pending.push_front(candidate.change);
        }
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use layr_collab::{open_change, queue_change};
    use layr_core::RepoConfig;
    use layr_core::{CacheDecl, CheckDecl, CommitOptions};
    use layr_net::{PeerPairState, PeerServer, pair_with_peer};
    use std::path::Path;

    fn tmp_home(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("layr2-run-{}-{}", name, uuid::Uuid::now_v7().simple()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn bisect_and_merge_queue_atomic_warm_cache_end_to_end() {
        let home = tmp_home("bisect-queue");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Configure layr.toml with a cache and a check that writes a build artifact into target/
        let mut rcfg = RepoConfig::default();
        rcfg.caches
            .insert("target".into(), CacheDecl { path: "target".into(), adapter: "none".into(), history: None, limit_gb: None });
        rcfg.checks.insert(
            "fast".into(),
            CheckDecl {
                command: "mkdir -p target && grep -q 'OK' val.txt && echo built > target/artifact.o".into(),
                save_caches: true,
                ..Default::default()
            },
        );
        rcfg.save(&main_dir).unwrap();

        // Build 5 commits where commit #4 introduces a bug (for bisect!)
        let mut oids = Vec::new();
        for i in 1..=5 {
            let body = if i < 4 { format!("OK {i}\n") } else { format!("BAD {i}\n") };
            fs::write(main_dir.join("val.txt"), body).unwrap();
            let c = repo.commit("main", CommitOptions { message: format!("c{i}"), ..Default::default() }).unwrap();
            oids.push(c[0].oid.clone());
        }

        let b = bisect(&repo, &oids[0], &oids[4], vec!["sh".into(), "-c".into(), "grep -q '^OK' val.txt".into()], None).unwrap();
        assert_eq!(b.first_bad_oid, oids[3], "bisect must pinpoint exact 4th commit");

        // Now test merge queue with Atomic Merge-with-Warm-Cache!
        repo.protect_ref("refs/heads/main", vec!["fast".into()], false).unwrap();
        let fix = repo.line_new("fix-it", Some(&oids[4]), None).unwrap();
        fs::write(Path::new(&fix.path).join("val.txt"), "OK fixed\n").unwrap();
        let fix_c = repo.commit("fix-it", CommitOptions { message: "fix val".into(), ..Default::default() }).unwrap();
        let ch = open_change(&repo, &fix_c[0].oid, "refs/heads/main", "Fix val.txt", "").unwrap();
        queue_change(&repo, &ch.id).unwrap();

        let drained = drain_merge_queue(&repo).unwrap();
        assert_eq!(drained.len(), 1);
        assert!(drained[0].merged, "reason: {}", drained[0].reason);
        assert_eq!(drained[0].warm_caches_attached, 1);

        // Verify main moved AND warm cache is attached to the new main head!
        let new_main = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        let plat = PlatformKey::for_adapter("none");
        let warm = CacheManager::find_warm_cache(&repo, &new_main, "target", &plat).unwrap();
        assert!(warm.is_some(), "main must carry the warm cache atomically on merge");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn live_remote_run_on_peer_over_http2() {
        let home_a = tmp_home("peer-a");
        let home_b = tmp_home("peer-b");
        let repo_a = Repo::init(&home_a, "demo").unwrap();
        let _repo_b = Repo::init(&home_b, "demo").unwrap();
        let main_dir = PathBuf::from(repo_a.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("msg.txt"), "hello-from-studio-1\n").unwrap();
        let c1 = repo_a.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let pair_state = std::sync::Arc::new(PeerPairState::generate(600, vec![], None));
        let code = pair_state.code().to_string();
        let handler = build_remote_run_handler(home_b.clone());

        let server = rt
            .block_on(async { PeerServer::bind(home_b.clone(), "127.0.0.1:0", Some(pair_state), Some(handler)).await.unwrap() });
        let addr = server.local_addr();

        // Pair peer A with peer B (1-command LAN pairing!)
        let pair = pair_with_peer(&home_a, Some("demo"), &format!("http://{addr}"), &code, vec![]).unwrap();
        let repo_a = Repo::open(&home_a, "demo").unwrap();

        // Execute `layr run @ --on <peer> -- cat msg.txt`!
        let res = run_workspace(
            &repo_a,
            RunSpec {
                rev: c1[0].oid.clone(),
                command: vec!["cat".into(), "msg.txt".into()],
                check_name: Some("remote-smoke".into()),
                on_peer: Some(pair.remote_name.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(res.stdout.trim(), "hello-from-studio-1");
        assert!(res.check_attachment_id.is_some());

        server.shutdown();
        let _ = fs::remove_dir_all(&home_a);
        let _ = fs::remove_dir_all(&home_b);
    }

    #[test]
    fn sandbox_blocks_outside_writes_and_secrets_and_hides_private_layer() {
        let home = tmp_home("sandbox");
        let outside = tmp_home("outside-host");
        let secret_file = outside.join("host-secret.txt");
        let forbidden_write = outside.join("escaped.txt");
        fs::write(&secret_file, "TOP_SECRET_HOST_CREDENTIAL\n").unwrap();

        let repo = Repo::init(&home, "demo").unwrap();
        repo.create_private_layer("private", vec![".env*".into()]).unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(main_dir.join("code.txt"), "public-code\n").unwrap();
        fs::write(main_dir.join(".env.prod"), "PROD_TOKEN=hidden_from_agent\n").unwrap();
        let pub_c = repo
            .commit("main", CommitOptions { message: "pub".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap();
        let _priv_c = repo
            .commit("main", CommitOptions { message: "priv".into(), layer: Some("private".into()), ..Default::default() })
            .unwrap();

        let sb = SandboxPolicy {
            enabled: true,
            no_private: true,
            no_network: true,
            deny_read_paths: vec![outside.clone()],
            ..Default::default()
        };

        // 1. Inside workspace: writing succeeds AND private layer `.env.prod` is invisible!
        let ok_res = run_workspace(
            &repo,
            RunSpec {
                rev: pub_c[0].oid.clone(),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo inside-ok > local_out.txt && test ! -e .env.prod && cat local_out.txt".into(),
                ],
                sandbox: sb.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ok_res.exit_code, 0, "stderr: {}", ok_res.stderr);
        assert_eq!(ok_res.stdout.trim(), "inside-ok");

        // 2. Writing outside workspace MUST BE BLOCKED by macOS Seatbelt / Linux Landlock!
        let escape_write = run_workspace(
            &repo,
            RunSpec {
                rev: pub_c[0].oid.clone(),
                command: vec!["sh".into(), "-c".into(), format!("echo pwn > '{}'", forbidden_write.display())],
                sandbox: sb.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(escape_write.exit_code, 0, "sandbox must block outside writes!");
        assert!(!forbidden_write.exists(), "escaped file must NOT exist on host!");

        // 3. Reading host secret outside workspace MUST BE BLOCKED!
        let escape_read = run_workspace(
            &repo,
            RunSpec {
                rev: pub_c[0].oid.clone(),
                command: vec!["sh".into(), "-c".into(), format!("cat '{}'", secret_file.display())],
                sandbox: sb.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(escape_read.exit_code, 0, "sandbox must block reading host secret!");
        assert!(!escape_read.stdout.contains("TOP_SECRET_HOST_CREDENTIAL"));

        // 4. --no-net blocks IPv4 TCP/UDP & IPv6 sockets while keeping AF_UNIX IPC working,
        //    both together with --sandbox and standalone (--no-net without --sandbox).
        let net_probe = concat!(
            "import errno, socket, sys\n",
            "if sys.platform == 'linux':\n",
            "    s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)\n",
            "    s1.send(b'ok'); assert s2.recv(2) == b'ok'; s1.close(); s2.close()\n",
            "for fam, kind in [(socket.AF_INET, socket.SOCK_STREAM), (socket.AF_INET, socket.SOCK_DGRAM), (socket.AF_INET6, socket.SOCK_STREAM)]:\n",
            "    try:\n",
            "        s = socket.socket(fam, kind)\n",
            "        s.settimeout(0.2)\n",
            "        s.connect(('127.0.0.1' if fam == socket.AF_INET else '::1', 9))\n",
            "        sys.exit(2)\n",
            "    except OSError as e:\n",
            "        if e.errno not in (errno.EACCES, errno.EPERM, errno.EAFNOSUPPORT): sys.exit(3)\n",
            "print('blocked-ok')\n",
        );
        for policy in [sb, SandboxPolicy { no_network: true, ..Default::default() }] {
            let res = run_workspace(
                &repo,
                RunSpec {
                    rev: pub_c[0].oid.clone(),
                    command: vec!["python3".into(), "-c".into(), net_probe.into()],
                    sandbox: policy,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(res.exit_code, 0, "no-net probe failed: stdout={} stderr={}", res.stdout, res.stderr);
            assert_eq!(res.stdout.trim(), "blocked-ok");
        }

        // 5. On Linux with Landlock ABI >= 6, --no-net scopes abstract AF_UNIX sockets (both
        //    STREAM and DGRAM) for standalone `--no-net` and combined `--sandbox --no-net`, while
        //    leaving SCOPE_SIGNAL off so job-control signaling still works.
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener};
            let abi = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
            if abi >= 6 {
                let tag = format!("{}-{}", std::process::id(), uuid::Uuid::now_v7().simple());
                let stream_name = format!("layr-test-abs-stream-{tag}");
                let dgram_name = format!("layr-test-abs-dgram-{tag}");
                let _listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&stream_name).unwrap()).unwrap();
                let _dgram = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(&dgram_name).unwrap()).unwrap();
                let abs_probe = [
                    "import errno, os, socket, sys",
                    "for kind, name, fn in [",
                    &format!("    (socket.SOCK_STREAM, b'\\x00{stream_name}', lambda s, a: s.connect(a)),"),
                    &format!("    (socket.SOCK_DGRAM, b'\\x00{dgram_name}', lambda s, a: s.sendto(b'x', a)),"),
                    "]:",
                    "    s = socket.socket(socket.AF_UNIX, kind)",
                    "    try:",
                    "        fn(s, name)",
                    "        sys.exit(2)",
                    "    except OSError as e:",
                    "        assert e.errno in (errno.EPERM, errno.EACCES), (kind, e)",
                    "    finally:",
                    "        s.close()",
                    "os.kill(os.getppid(), 0)",
                    "print('abs-blocked-ok')",
                ]
                .join("\n");
                for enabled in [false, true] {
                    let res = run_workspace(
                        &repo,
                        RunSpec {
                            rev: pub_c[0].oid.clone(),
                            command: vec!["python3".into(), "-c".into(), abs_probe.clone()],
                            sandbox: SandboxPolicy { enabled, no_network: true, ..Default::default() },
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    assert_eq!(
                        res.exit_code, 0,
                        "abstract unix probe (enabled={enabled}) failed: stdout={} stderr={}",
                        res.stdout, res.stderr
                    );
                    assert_eq!(res.stdout.trim(), "abs-blocked-ok");
                }
            } else {
                eprintln!("skipping Landlock ABI v6 abstract-socket probe (kernel ABI={abi})");
            }
        }

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn speculative_merge_queue_runs_parallel_and_recovers_around_bad_change() {
        let home = tmp_home("spec-queue");
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        let mut rcfg = RepoConfig::default();
        rcfg.checks.insert(
            "smoke".into(),
            CheckDecl { command: "sleep 0.15 && test ! -f bad.txt".into(), save_caches: false, ..Default::default() },
        );
        rcfg.save(&main_dir).unwrap();
        fs::write(main_dir.join("base.txt"), "base\n").unwrap();
        let base = repo.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        repo.protect_ref("refs/heads/main", vec!["smoke".into()], false).unwrap();

        // Queue 3 changes: C1 (good), C2 (bad -> adds bad.txt), C3 (good)
        let l1 = repo.line_new("c1", Some(&base[0].oid), None).unwrap();
        fs::write(Path::new(&l1.path).join("f1.txt"), "one\n").unwrap();
        let c1 = repo.commit("c1", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();
        let ch1 = open_change(&repo, &c1[0].oid, "refs/heads/main", "C1 good", "").unwrap();
        queue_change(&repo, &ch1.id).unwrap();

        let l2 = repo.line_new("c2", Some(&base[0].oid), None).unwrap();
        fs::write(Path::new(&l2.path).join("bad.txt"), "breaks ci\n").unwrap();
        let c2 = repo.commit("c2", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap();
        let ch2 = open_change(&repo, &c2[0].oid, "refs/heads/main", "C2 bad", "").unwrap();
        queue_change(&repo, &ch2.id).unwrap();

        let l3 = repo.line_new("c3", Some(&base[0].oid), None).unwrap();
        fs::write(Path::new(&l3.path).join("f3.txt"), "three\n").unwrap();
        let c3 = repo.commit("c3", CommitOptions { message: "c3".into(), ..Default::default() }).unwrap();
        let ch3 = open_change(&repo, &c3[0].oid, "refs/heads/main", "C3 good", "").unwrap();
        queue_change(&repo, &ch3.id).unwrap();

        let outcomes = drain_merge_queue_speculative(&repo, SpeculativeQueueOptions { max_parallel: 3, peers: vec![] }).unwrap();
        assert_eq!(outcomes.len(), 3, "outcomes: {outcomes:?}");
        assert!(outcomes.iter().any(|o| o.change_id == ch1.id && o.merged), "outcomes={outcomes:?}");
        assert!(outcomes.iter().any(|o| o.change_id == ch2.id && !o.merged), "outcomes={outcomes:?}");
        assert!(outcomes.iter().any(|o| o.change_id == ch3.id && o.merged), "outcomes={outcomes:?}");

        // Verify final main has BOTH f1.txt and f3.txt and NO bad.txt!
        let final_head = repo.get_ref("main", "refs/heads/main").unwrap().unwrap().target_oid;
        let final_commit = repo.get_commit(&final_head).unwrap().unwrap();
        let files = repo.read_commit_files(&final_commit).unwrap();
        assert!(files.contains_key("f1.txt"));
        assert!(files.contains_key("f3.txt"));
        assert!(!files.contains_key("bad.txt"));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn check_inputs_globs_skip_unchanged_and_rerun_when_matching_file_changes() {
        let home = std::env::temp_dir().join(format!("layr2-inputs-skip-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "inputsproj").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        let counter_file = home.join("run_count.txt");

        let mut rcfg = RepoConfig::default();
        rcfg.checks.insert(
            "rust-unit".into(),
            CheckDecl {
                command: format!("echo run >> '{}'", counter_file.display()),
                save_caches: false,
                tools: Some(vec![]),
                inputs: vec!["src/**/*.rs".into(), "Cargo.toml".into()],
                ..Default::default()
            },
        );
        rcfg.save(&main_dir).unwrap();
        fs::create_dir_all(main_dir.join("src")).unwrap();
        fs::write(main_dir.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(main_dir.join("README.md"), "v1\n").unwrap();
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();
        let c1_oid = c1[0].oid.clone();

        // 1. First run executes the command
        let r1 =
            run_workspace(&repo, RunSpec { rev: c1_oid.clone(), check_name: Some("rust-unit".into()), ..Default::default() })
                .unwrap();
        assert_eq!(r1.exit_code, 0);
        assert!(!r1.skipped_unchanged);
        assert_eq!(fs::read_to_string(&counter_file).unwrap().lines().count(), 1);

        // 2. Docs-only commit on feature line (does NOT match `src/**/*.rs` or `Cargo.toml`) -> skipped!
        repo.protect_ref("refs/heads/main", vec!["rust-unit".into()], false).unwrap();
        let feat = repo.line_new("feat-docs", Some(&c1_oid), None).unwrap();
        let feat_dir = PathBuf::from(&feat.path);
        fs::write(feat_dir.join("README.md"), "v2 docs only\n").unwrap();
        let c2 = repo.commit("feat-docs", CommitOptions { message: "docs".into(), ..Default::default() }).unwrap();
        let c2_oid = c2[0].oid.clone();
        let r2 = run_workspace(
            &repo,
            RunSpec {
                rev: c2_oid.clone(),
                line_context: Some("feat-docs".into()),
                check_name: Some("rust-unit".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r2.exit_code, 0);
        assert!(r2.skipped_unchanged, "docs-only commit must skip rust-unit check");
        assert_eq!(r2.reused_from_commit.as_deref(), Some(c1_oid.as_str()));
        assert_eq!(fs::read_to_string(&counter_file).unwrap().lines().count(), 1);
        // Protected merge gate intentionally refuses a partial glob-only skip (requires an
        // authoritative execution or exact tree match), while local run still skipped fast!
        assert_eq!(check_merge_gate(&repo, "refs/heads/main", &c2_oid, None).unwrap(), vec!["check:rust-unit".to_string()]);

        // 2b. Record a verified failure for the same check under a different fingerprint on c2 ->
        //     rerunning rust-unit on c2 MUST NOT reuse c1's older pass!
        let _ = layr_collab::attach_with_blobs(
            &repo,
            "commit",
            &c2_oid,
            layr_collab::AttachmentKind::Check,
            serde_json::json!({ "check": "rust-unit", "exit_code": 1, "check_fingerprint": "other-fp" }),
            Vec::new(),
        )
        .unwrap();
        let r2_after_fail = run_workspace(
            &repo,
            RunSpec {
                rev: c2_oid.clone(),
                line_context: Some("feat-docs".into()),
                check_name: Some("rust-unit".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!r2_after_fail.skipped_unchanged, "newer verified failure under different fp must block check reuse");

        // 2c. Remote run MUST reject --no-net even when supplied alone (without --sandbox).
        let remote_err = run_workspace(
            &repo,
            RunSpec {
                rev: c2_oid.clone(),
                on_peer: Some("fake-peer".into()),
                command: vec!["true".into()],
                sandbox: SandboxPolicy { no_network: true, ..Default::default() },
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(remote_err.to_string().contains("--no-net"), "expected --no-net refusal, got: {remote_err}");

        // 3. Edit `src/lib.rs` (matches `src/**/*.rs`) -> MUST execute fresh!
        fs::write(feat_dir.join("src/lib.rs"), "pub fn a() { 1; }\n").unwrap();
        let c3 = repo.commit("feat-docs", CommitOptions { message: "edit rs".into(), ..Default::default() }).unwrap();
        let r3 = run_workspace(
            &repo,
            RunSpec {
                rev: c3[0].oid.clone(),
                line_context: Some("feat-docs".into()),
                check_name: Some("rust-unit".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r3.exit_code, 0);
        assert!(!r3.skipped_unchanged, "editing src/lib.rs must rerun rust-unit");
        assert_eq!(fs::read_to_string(&counter_file).unwrap().lines().count(), 3);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn bisect_skip_inconclusive_and_queue_sweep_preserves_user_lines() {
        let home = std::env::temp_dir().join(format!("layr-run-r1-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        // Chain: good -> A (125 skip) -> B (fail)
        fs::write(main_dir.join("step.txt"), "good\n").unwrap();
        let c_good = repo.commit("main", CommitOptions { message: "good".into(), ..Default::default() }).unwrap()[0].oid.clone();
        fs::write(main_dir.join("step.txt"), "skip\n").unwrap();
        let _c_skip = repo.commit("main", CommitOptions { message: "skip".into(), ..Default::default() }).unwrap()[0].oid.clone();
        fs::write(main_dir.join("step.txt"), "bad\n").unwrap();
        let c_bad = repo.commit("main", CommitOptions { message: "bad".into(), ..Default::default() }).unwrap()[0].oid.clone();

        let err = bisect(
            &repo,
            &c_good,
            &c_bad,
            vec![
                "sh".into(),
                "-c".into(),
                "v=$(cat step.txt); [ \"$v\" = good ] && exit 0; [ \"$v\" = skip ] && exit 125; exit 1".into(),
            ],
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("inconclusive"), "expected inconclusive bisect error, got: {err}");

        // User line named `_queue-user` MUST NOT be swept by drain_merge_queue!
        let user_line = repo.line_new("_queue-user", None, None).unwrap();
        fs::write(PathBuf::from(&user_line.path).join("wip.txt"), "keep-me").unwrap();
        let _ = drain_merge_queue(&repo).unwrap();
        assert!(repo.get_line("_queue-user").unwrap().is_some(), "drain_merge_queue deleted user line!");
        assert!(PathBuf::from(&user_line.path).join("wip.txt").is_file());
        // Round 43: run_workspace propagates LAYR_HOME and strips LAYR_PROJECT/LAYR_LINE so child cwd wins!
        let child_out = build_sandboxed_command(
            "sh",
            &["-c".into(), "printf %s \"$LAYR_HOME\"".into()],
            &main_dir,
            &repo.home,
            &SandboxPolicy::default(),
        )
        .unwrap()
        .output()
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&child_out.stdout), repo.home.to_string_lossy());
        let env_run = run_workspace(
            &repo,
            RunSpec {
                rev: c_good.clone(),
                line_context: Some("dev".into()),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '%s|%s|%s' \"$LAYR_HOME\" \"${LAYR_PROJECT:-}\" \"${LAYR_LINE:-}\"".into(),
                ],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(env_run.stdout, format!("{}||", repo.home.display()));
        assert_eq!(remote_run_timeout(), std::time::Duration::from_secs(DEFAULT_REMOTE_RUN_TIMEOUT_SECS));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn stale_line_run_warns_for_named_and_head_revs_only() {
        let home = std::env::temp_dir().join(format!("layr-run-stale-{}", uuid::Uuid::now_v7().simple()));
        let repo = Repo::init(&home, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);

        fs::write(main_dir.join("v.txt"), "one\n").unwrap();
        let c1 = repo.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap()[0].oid.clone();
        let side = repo.line_new("side", Some(&c1), None).unwrap();
        fs::write(PathBuf::from(&side.path).join("v.txt"), "two\n").unwrap();
        let c2 = repo.commit("side", CommitOptions { message: "c2".into(), ..Default::default() }).unwrap()[0].oid.clone();
        repo.set_ref("main", "refs/heads/main", &c2, false).unwrap();

        let run_with = |rev: &str, line_ctx: Option<&str>, expected: &str| {
            let job = Arc::new(Job::new(&repo, None).unwrap());
            let res = run_workspace(
                &repo,
                RunSpec {
                    job: Some(job.clone()),
                    rev: rev.into(),
                    line_context: line_ctx.map(str::to_owned),
                    command: vec!["sh".into(), "-c".into(), format!("test \"$(cat v.txt)\" = {expected}")],
                    ..Default::default()
                },
            )
            .unwrap();
            let warnings = job.cache_warnings.lock().unwrap().clone();
            (res, warnings)
        };

        let (r_name, w_name) = run_with("main", None, "one");
        assert_eq!((r_name.exit_code, r_name.commit_oid.as_str()), (0, c1.as_str()));
        assert_eq!(r_name.run.as_ref().unwrap().freshness, "current");
        assert!(w_name.iter().any(|w| w.contains("line 'main' is behind refs/heads/main")), "{w_name:?}");

        let (r_at, w_at) = run_with("@", Some("main"), "one");
        assert_eq!((r_at.exit_code, r_at.commit_oid.as_str()), (0, c1.as_str()));
        assert_eq!(r_at.run.as_ref().unwrap().freshness, "current");
        assert!(w_at.iter().any(|w| w.contains("line 'main' is behind refs/heads/main")), "{w_at:?}");

        let (r_ref, w_ref) = run_with("refs/heads/main", Some("main"), "two");
        assert_eq!((r_ref.exit_code, r_ref.commit_oid.as_str()), (0, c2.as_str()));
        assert_eq!(r_ref.run.as_ref().unwrap().freshness, "unknown");
        assert!(w_ref.is_empty(), "{w_ref:?}");

        let (r_oid, w_oid) = run_with(&c2, Some("main"), "two");
        assert_eq!((r_oid.exit_code, r_oid.commit_oid.as_str()), (0, c2.as_str()));
        assert_eq!(r_oid.run.as_ref().unwrap().freshness, "unknown");
        assert!(w_oid.is_empty(), "{w_oid:?}");

        let (r_side, w_side) = run_with("side", Some("main"), "two");
        assert_eq!((r_side.exit_code, r_side.commit_oid.as_str()), (0, c2.as_str()));
        assert_eq!(r_side.run.as_ref().unwrap().freshness, "current");
        assert!(w_side.is_empty(), "{w_side:?}");

        // Parent suffix rev (`side^`) does not track a workspace even if it points to `main`'s commit.
        let (r_parent, w_parent) = run_with("side^", Some("main"), "one");
        assert_eq!((r_parent.exit_code, r_parent.commit_oid.as_str()), (0, c1.as_str()));
        assert_eq!(r_parent.run.as_ref().unwrap().freshness, "unknown");
        assert!(w_parent.is_empty(), "{w_parent:?}");

        // Dirty `main` does not taint `side`, and dirty `side` reports `stale` even from clean `main`.
        fs::write(main_dir.join("v.txt"), "dirty-main\n").unwrap();
        let (r_side_clean, _) = run_with("side", Some("main"), "two");
        assert_eq!(r_side_clean.run.as_ref().unwrap().freshness, "current");
        fs::write(PathBuf::from(&side.path).join("v.txt"), "dirty-side\n").unwrap();
        let (r_side_dirty, _) = run_with("side", Some("main"), "two");
        assert_eq!(r_side_dirty.run.as_ref().unwrap().freshness, "stale");
        fs::write(main_dir.join("v.txt"), "one\n").unwrap();

        // Explicit commit OID with declared `tools` still reuses pre-lease when the active line is
        // clean at that commit, while reporting `freshness == "unknown"`.
        let side_dir = PathBuf::from(&side.path);
        fs::write(side_dir.join("v.txt"), "two\n").unwrap();
        let mut rcfg = layr_core::RepoConfig::default();
        rcfg.checks.insert(
            "tooled".into(),
            layr_core::CheckDecl {
                command: "true".into(),
                inputs: vec!["v.txt".into()],
                tools: Some(vec!["cargo".into()]),
                ..Default::default()
            },
        );
        rcfg.save(&side_dir).unwrap();
        let c3 = repo.commit("side", CommitOptions { message: "c3".into(), ..Default::default() }).unwrap()[0].oid.clone();
        let first = run_workspace(
            &repo,
            RunSpec {
                rev: c3.clone(),
                line_context: Some("side".into()),
                check_name: Some("tooled".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((first.exit_code, first.skipped_unchanged), (0, false));
        let _lease = MachineLease::acquire(&home, LeaseMode::Exclusive).unwrap();
        let reused = run_workspace(
            &repo,
            RunSpec {
                rev: c3.clone(),
                line_context: Some("side".into()),
                check_name: Some("tooled".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!((reused.exit_code, reused.skipped_unchanged), (0, true));
        assert_eq!(reused.run.as_ref().unwrap().freshness, "unknown");

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn remote_run_and_speculative_drain_keep_unref_commits_as_push_roots() {
        use layr_collab::{open_change, queue_change};
        use layr_core::{CheckDecl, CommitOptions, RepoConfig};
        use layr_net::{PeerPairState, PeerServer, pair_with_peer};

        let mk_home = |tag: &str| std::env::temp_dir().join(format!("layr-run-rv-{tag}-{}", uuid::Uuid::now_v7().simple()));
        let paired = |ha: &Path, hb: &Path, rt: &tokio::runtime::Runtime| -> (PeerServer, String) {
            let st = std::sync::Arc::new(PeerPairState::generate_with_caps(
                600,
                vec!["read".into(), "write".into(), "run".into(), "admin".into()],
                vec![],
                None,
            ));
            let code = st.code().to_string();
            let handler = build_remote_run_handler(hb.to_path_buf());
            let server =
                rt.block_on(async { PeerServer::bind(hb.to_path_buf(), "127.0.0.1:0", Some(st), Some(handler)).await.unwrap() });
            let pair = pair_with_peer(ha, Some("demo"), &format!("http://{}", server.local_addr()), &code, vec![]).unwrap();
            (server, pair.remote_name)
        };

        // 1. `layr run <amended-away oid> --on <peer>` succeeds even with no ref pointing to `old`.
        let (ha, hb) = (mk_home("a1"), mk_home("b1"));
        let a = Repo::init(&ha, "demo").unwrap();
        let _b = Repo::init(&hb, "demo").unwrap();
        let dir = PathBuf::from(a.get_line("main").unwrap().unwrap().path);
        fs::write(dir.join("m.txt"), "one\n").unwrap();
        a.commit("main", CommitOptions { message: "c0".into(), ..Default::default() }).unwrap();
        fs::write(dir.join("m.txt"), "old\n").unwrap();
        let old = a.commit("main", CommitOptions { message: "c1".into(), ..Default::default() }).unwrap();
        fs::write(dir.join("m.txt"), "new\n").unwrap();
        a.commit("main", CommitOptions { message: "c1b".into(), amend: true, ..Default::default() }).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (server, remote) = paired(&ha, &hb, &rt);
        let a = Repo::open(&ha, "demo").unwrap();
        let res = run_workspace(
            &a,
            RunSpec {
                rev: old[0].oid.clone(),
                command: vec!["cat".into(), "m.txt".into()],
                on_peer: Some(remote.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(res.stdout.trim(), "old");

        // 1b. Remote run with a mutually granted private layer reads updated private content without advancing refs.
        let b_repo = Repo::open(&hb, "demo").unwrap();
        a.create_private_layer("sec", vec![".env".into()]).unwrap();
        let main_c = a
            .commit("main", CommitOptions { message: "add sec".into(), layer: Some("main".into()), ..Default::default() })
            .unwrap()[0]
            .oid
            .clone();
        fs::write(dir.join(".env"), "old-secret\n").unwrap();
        let s1 =
            a.commit("main", CommitOptions { message: "s1".into(), layer: Some("sec".into()), ..Default::default() }).unwrap()[0]
                .oid
                .clone();
        let b_peer = b_repo.global_cfg.peer.clone();
        a.grant_layer_to_peer("sec", &b_peer.id, &b_peer.box_public_bytes().unwrap()).unwrap();
        let mut gcfg = layr_core::GlobalConfig::load_or_init(&ha).unwrap();
        gcfg.remotes.get_mut(&remote).unwrap().layers = vec!["*".into()];
        gcfg.save(&ha).unwrap();
        let a = Repo::open(&ha, "demo").unwrap();
        layr_net::sync_push_with_options(
            &a,
            &remote,
            layr_net::PushOptions { include_caches: Some(false), ..Default::default() },
        )
        .unwrap();
        fs::write(dir.join(".env"), "new-secret\n").unwrap();
        let _s2 =
            a.commit("main", CommitOptions { message: "s2".into(), layer: Some("sec".into()), ..Default::default() }).unwrap()[0]
                .oid
                .clone();
        let priv_res = run_workspace(
            &a,
            RunSpec {
                rev: main_c.clone(),
                command: vec!["cat".into(), ".env".into()],
                on_peer: Some(remote),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(priv_res.stdout.trim(), "new-secret");
        assert_eq!(b_repo.get_ref("sec", "refs/layers/sec/heads/main").unwrap().unwrap().target_oid, s1);

        // Requesting an unavailable private revision on the runner must fail closed (never fall back to stale s1).
        let bad_req = RemoteRunRequest {
            project: "demo".into(),
            commit_oid: main_c,
            command: vec!["cat".into(), ".env".into()],
            check_name: None,
            save_caches: false,
            env: BTreeMap::new(),
            layers: BTreeMap::from([("sec".into(), "deadbeef".repeat(8))]),
            requester_peer_id: None,
        };
        let bad_err = build_remote_run_handler(hb.clone())(bad_req).unwrap_err();
        assert!(bad_err.to_string().contains("unavailable on runner"), "{bad_err:#}");
        server.shutdown();
        let _ = (fs::remove_dir_all(&ha), fs::remove_dir_all(&hb));

        // 2. Speculative queue drain on a peer merges both changes (second is an unref rebased candidate).
        let (ha, hb) = (mk_home("a2"), mk_home("b2"));
        let a = Repo::init(&ha, "demo").unwrap();
        let _b = Repo::init(&hb, "demo").unwrap();
        let dir = PathBuf::from(a.get_line("main").unwrap().unwrap().path);
        let mut rcfg = RepoConfig::default();
        rcfg.checks.insert("smoke".into(), CheckDecl { command: "true".into(), save_caches: false, ..Default::default() });
        rcfg.save(&dir).unwrap();
        fs::write(dir.join("base.txt"), "base\n").unwrap();
        let base = a.commit("main", CommitOptions { message: "base".into(), ..Default::default() }).unwrap();
        a.protect_ref("refs/heads/main", vec!["smoke".into()], false).unwrap();
        for n in ["c1", "c2"] {
            let l = a.line_new(n, Some(&base[0].oid), None).unwrap();
            fs::write(Path::new(&l.path).join(format!("{n}.txt")), n).unwrap();
            let c = a.commit(n, CommitOptions { message: n.into(), ..Default::default() }).unwrap();
            let ch = open_change(&a, &c[0].oid, "refs/heads/main", n, "").unwrap();
            queue_change(&a, &ch.id).unwrap();
        }
        let (server, remote) = paired(&ha, &hb, &rt);
        let a = Repo::open(&ha, "demo").unwrap();
        let out = drain_merge_queue_speculative(&a, SpeculativeQueueOptions { max_parallel: 2, peers: vec![remote] }).unwrap();
        server.shutdown();
        assert!(out.iter().all(|o| o.merged), "{out:?}");
        let _ = (fs::remove_dir_all(&ha), fs::remove_dir_all(&hb));

        // 3. `bisect_with_host` routes probes through the provided RunHost (FUSE3 / FSKit).
        let hb_dir = mk_home("bisect-host");
        let br = Repo::init(&hb_dir, "demo").unwrap();
        let bmain = PathBuf::from(br.get_line("main").unwrap().unwrap().path);
        fs::write(bmain.join("x.txt"), "good\n").unwrap();
        let good = br.commit("main", CommitOptions { message: "good".into(), ..Default::default() }).unwrap()[0].oid.clone();
        fs::write(bmain.join("x.txt"), "bad\n").unwrap();
        let bad = br.commit("main", CommitOptions { message: "bad".into(), ..Default::default() }).unwrap()[0].oid.clone();
        struct CountingHost(std::sync::atomic::AtomicUsize);
        impl RunHost for CountingHost {
            fn mount(&self, _repo: &Repo, _line: &LineRecord, _warm: &mut layr_cache::FuseWarmCaches) -> Result<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                bail!("sentinel-host-invoked")
            }
            fn unmount(&self, _repo: &Repo, _line: &str) -> bool {
                true
            }
            fn changes(&self, _repo: &Repo, _line: &str, _token: &str) -> Option<(String, Vec<String>)> {
                None
            }
        }
        let host = CountingHost(std::sync::atomic::AtomicUsize::new(0));
        let err = bisect_with_host(&br, &good, &bad, vec!["true".into()], None, Some(&host)).unwrap_err();
        assert!(err.to_string().contains("sentinel-host-invoked"), "{err:#}");
        assert!(host.0.load(std::sync::atomic::Ordering::Relaxed) >= 1, "bisect_with_host must call RunHost::mount");
        let _ = fs::remove_dir_all(&hb_dir);
    }

    #[test]
    fn cold_build_cache_populated_under_save_caches_false_emits_diagnostic() {
        let dir = env::temp_dir().join(format!("layr2-run-cold-warn-{}-{}", std::process::id(), uuid::Uuid::now_v7()));
        let repo = Repo::init(&dir, "demo").unwrap();
        let main_dir = PathBuf::from(repo.get_line("main").unwrap().unwrap().path);
        fs::write(
            main_dir.join("layr.toml"),
            "[caches.cargo]\npath = \"target\"\nadapter = \"cargo\"\n\
             [caches.unused]\npath = \"unused_target\"\nadapter = \"cargo\"\n\
             [caches.raw]\npath = \"raw_out\"\nadapter = \"none\"\n\
             [checks.fast]\ncommand = \"mkdir -p target/debug raw_out && printf x > target/debug/a.rlib && printf y > raw_out/z\"\nsave_caches = false\n",
        )
        .unwrap();
        repo.commit("main", CommitOptions { message: "seed".into(), ..Default::default() }).unwrap();

        let job = Arc::new(Job::new(&repo, None).unwrap());
        let res = run_workspace(
            &repo,
            RunSpec { job: Some(job.clone()), rev: "main".into(), check_name: Some("fast".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(res.exit_code, 0);
        let warnings = job.cache_warnings.lock().unwrap().clone();
        assert!(
            warnings.iter().any(|w| w.contains("cold cache(s) [cargo]") && w.contains("save_caches = false")),
            "expected cold cargo cache diagnostic (without empty unused or raw adapter): {warnings:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.contains("unused") || w.contains("raw")),
            "must not warn on untouched or adapter=none caches: {warnings:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
