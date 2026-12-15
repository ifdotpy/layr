//! Unified ephemeral `Workspace::run`, `bisect`, `--on <peer>` LAN offload,
//! and automated `drain_merge_queue` with Atomic Merge-with-Warm-Cache (ADR-0006, ADR-0007).

mod job;
pub use job::Job;
pub mod lease;
pub mod sandbox;
pub use lease::{resolve_lease_mode, LeaseMode, MachineLease, LEASE_TICKET_ENV, RUN_SLOTS_ENV};
pub use sandbox::{build_sandboxed_command, SandboxPolicy};

use anyhow::{anyhow, bail, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use layr_cache::{CacheEntryRecord, CacheManager, PlatformKey};
use layr_collab::{
    atomic_merge_with_warm_cache_cas, attach_with_blobs, check_merge_gate, check_non_check_gate,
    list_attachments, list_changes, reopen_if_queued, verify_attachment, AttachmentKind,
    ChangeStatus, QueueDrainOutcome, WarmCacheAttach,
};
use layr_core::{now_unix, CheckDecl, LineRecord, Repo};
use layr_net::{
    sync_push, PeerClient, RemoteRunHandler, RemoteRunRequest, RemoteRunResponse, RemoteTransport,
};
use layr_objects::ObjectId;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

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

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[cfg(unix)]
fn file_stat_tuple(m: fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}
#[cfg(not(unix))]
fn file_stat_tuple(m: fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    let mt = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
    (0, 0, m.len(), mt.as_secs() as i64, mt.subsec_nanos() as i64, 0, 0)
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
type CheckEnv = BTreeMap<std::ffi::OsString, std::ffi::OsString>;

fn check_environment(repo: &Repo, spec: &RunSpec) -> CheckEnv {
    let mut env: CheckEnv = std::env::vars_os().collect();
    env.insert("LAYR_HOME".into(), repo.home.as_os_str().into());
    env.remove(std::ffi::OsStr::new("LAYR_PROJECT"));
    env.remove(std::ffi::OsStr::new("LAYR_LINE"));
    env.extend(spec.env.iter().map(|(k, v)| (k.into(), v.into())));
    // Only the acquired lease can supply a ticket, including validated re-entry.
    for name in ["LAYR_RUN_ID", "LAYR_COMMIT", LEASE_TICKET_ENV] {
        env.remove(std::ffi::OsStr::new(name));
    }
    env
}

struct Fingerprints {
    strict: String,
    comparison: Option<String>,
}

fn check_fingerprint(spec: &RunSpec, decl: &CheckDecl, heads: &BTreeMap<String, String>,
                     env: &CheckEnv, mut command: impl FnMut(&str) -> Option<std::process::Command>) -> Option<Fingerprints> {
    let mut path = BTreeMap::new();
    if let Some(value) = env.get(std::ffi::OsStr::new("PATH")) {
        path.insert("PATH".into(), value.to_str()?.into());
    }
    let tools = layr_cache::adapters::check_tools(decl.tools.as_deref()?, &path, |bin| {
        let mut probe = command(bin)?;
        probe.env_clear().envs(env);
        Some(probe)
    })?;
    let mut inputs = decl.inputs.clone();
    inputs.sort();
    let leased = !matches!(spec.lease, LeaseMode::Disabled);
    let data = serde_json::to_vec(&("layr-check-fp-v5", std::env::consts::OS, std::env::consts::ARCH,
        &spec.check_name, &spec.command, inputs, tools, &decl.metrics, &spec.sandbox, leased, heads)).ok()?;
    let mut hash = blake3::Hasher::new();
    hash.update(&data);
    // Domain-separate an explicit comparison policy, even an empty one.
    let comparison = decl.compare_env.as_ref().filter(|_| decl.metrics.is_some()).map(|names| {
        let mut selected = hash.clone();
        selected.update(b"compare-env-v1\0");
        for name in names.iter().collect::<std::collections::BTreeSet<_>>() {
            selected.update(name.as_bytes()).update(&[0]);
            match env.get(std::ffi::OsStr::new(name)) {
                Some(value) => { selected.update(&[1]).update(value.as_encoded_bytes()).update(&[0]); }
                None => { selected.update(&[0]); }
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
        let g = GlobBuilder::new(pat)
            .literal_separator(true)
            .build()
            .with_context(|| format!("invalid check input glob '{pat}'"))?;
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
    if decl.inputs.is_empty() { return Ok(None); }
    let glob_set = compile_input_globs(&decl.inputs)?;

    // Walk first-parent chain up to 100 commits (including `commit_oid` itself for identical rerun).
    let mut cur = Some(commit_oid.to_string());
    let mut seen = std::collections::HashSet::new();
    let mut steps = 0usize;

    while let Some(cand_oid) = cur {
        if !seen.insert(cand_oid.clone()) || steps >= 100 {
            break;
        }
        steps += 1;

        let atts = list_attachments(repo, Some("commit"), Some(&cand_oid), Some(AttachmentKind::Check))?;
        let verified_exec: Vec<&layr_collab::AttachmentRecord> = atts
            .iter()
            .filter(|att| {
                att.payload.get("check").and_then(|v| v.as_str()) == Some(check_name)
                    && att.payload.get("reused_from_commit").is_none()
                    && verify_attachment(repo, att).unwrap_or(false)
            })
            .collect();
        // Find the LATEST verified actual execution matching this check & fingerprint.
        let latest_match = verified_exec.iter().enumerate().rev().find(|(_, att)| {
            att.payload.get("check_fingerprint").and_then(|v| v.as_str())
                == Some(expected_fp)
        });
        let any_failure = |min_ts: Option<(i64, usize)>| -> bool {
            verified_exec.iter().enumerate().any(|(idx, att)| {
                att.payload.get("exit_code").and_then(|v| v.as_i64()) != Some(0)
                    && min_ts.is_none_or(|(ts, m_idx)| att.created_at >= ts || idx > m_idx)
            })
        };

        if let Some((match_idx, anc_att)) = latest_match {
            // Fail-closed: never reuse a pass if it failed OR if ANY verified execution for the
            // same check name (any fingerprint!) failed at/after `anc_att` (incl. same-second ties).
            if anc_att.payload.get("exit_code").and_then(|v| v.as_i64()) != Some(0)
                || any_failure(Some((anc_att.created_at, match_idx)))
            {
                break;
            }
            let changed_paths = repo
                .changed_paths_between(&cand_oid, commit_oid)?
                .ok_or_else(|| anyhow!("unable to diff '{cand_oid}'..'{commit_oid}'"))?;
            let touches_input = changed_paths.iter().any(|p| glob_set.is_match(p));
            if !touches_input {
                // If `commit_oid` (or any intermediate commit on the walk to `cand_oid`) merges
                // additional parent branches, verify NONE of them carry a verified failure for
                // `check_name` (bounded BFS fail-closed).
                if cand_oid != commit_oid {
                    let mut q = std::collections::VecDeque::from([commit_oid.to_string()]);
                    let mut bfs_seen = std::collections::HashSet::from([cand_oid.clone()]);
                    let mut budget = 0usize;
                    while let Some(oid) = q.pop_front() {
                        if !bfs_seen.insert(oid.clone()) { continue; }
                        budget += 1;
                        if budget > 100 { return Ok(None); }
                        if oid != commit_oid {
                            let b_atts = list_attachments(repo, Some("commit"), Some(&oid), Some(AttachmentKind::Check))?;
                            let has_fail = b_atts.iter().any(|att| {
                                att.payload.get("check").and_then(|v| v.as_str()) == Some(check_name)
                                    && att.payload.get("reused_from_commit").is_none()
                                    && att.payload.get("exit_code").and_then(|v| v.as_i64()) != Some(0)
                                    && verify_attachment(repo, att).unwrap_or(false)
                            });
                            if has_fail { return Ok(None); }
                        }
                        let Some(c) = repo.get_commit(&oid)? else { return Ok(None); };
                        for p in c.parents {
                            if !bfs_seen.contains(&p) { q.push_back(p); }
                        }
                    }
                }
                let exact_tree_reuse = changed_paths.is_empty();
                let new_att = attach_with_blobs(
                    repo,
                    "commit",
                    commit_oid,
                    AttachmentKind::Check,
                    serde_json::json!({
                        "check": check_name,
                        "exit_code": 0,
                        "duration_ms": 0,
                        "command": command,
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "check_fingerprint": expected_fp,
                        "reused_from_commit": cand_oid,
                        "reused_attachment_id": anc_att.id,
                        "exact_tree_reuse": exact_tree_reuse,
                    }),
                    Vec::new(),
                )?;
                return Ok(Some(RunResult {
                    run: None,
                    commit_oid: commit_oid.to_string(),
                    exit_code: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    duration_ms: 0,
                    runner_peer: repo.global_cfg.peer.id.clone(),
                    workspace_path: None,
                    check_attachment_id: Some(new_att.id),
                    saved_caches: Vec::new(),
                    skipped_unchanged: true,
                    reused_from_commit: Some(cand_oid),
                }));
            }
            // Nearest passing ancestor had matching inputs modified -> must run fresh.
            break;
        } else if any_failure(None) {
            // A verified failure for this check exists on a newer commit (even under a different
            // fingerprint) — never walk past it to reuse an older pass!
            break;
        }

        cur = repo
            .get_commit(&cand_oid)?
            .and_then(|c| c.parents.into_iter().next());
    }
    Ok(None)
}

/// Single unified ephemeral execution entrypoint (`ADR-0007`).
/// Handles local ad-hoc runs, named `--check` runs, and `--on <peer>` LAN offload.
pub fn run_workspace(repo: &Repo, spec: RunSpec) -> Result<RunResult> {
    run_with_host(repo, spec, None, None)
}

/// The host owns the kernel mount. Lease, execution, attestation and cleanup
/// have the same ordering for mounted and materialized workspaces.
pub trait RunHost {
    fn mount(&self, repo: &Repo, line: &LineRecord, warm: &mut layr_cache::FuseWarmCaches) -> Result<()>;
    fn live(&self, repo: &Repo, id: &str) -> bool;
    fn unmount(&self, repo: &Repo, id: &str) -> bool;
}

struct RunGuard<'a> {
    repo: &'a Repo,
    id: &'a str,
    root: &'a std::path::Path,
    lock_path: PathBuf,
    mounted: Option<&'a dyn RunHost>,
    keep: bool,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if !self.keep && self.mounted.is_none_or(|host| host.unmount(self.repo, self.id)) {
            let _ = fs::remove_dir_all(self.root);
            for dir in ["caches", "vfs-state"] {
                let _ = fs::remove_dir_all(self.repo.project_dir.join(dir).join(self.id));
            }
            let _ = fs::remove_dir_all(self.repo.project_dir.join("git").join(format!("{}.git", self.id)));
        }
        let _ = fs::remove_file(&self.lock_path);
    }
}

pub type FailureHook<'a> = &'a dyn Fn(&std::path::Path, &RunSpec, i32, &BTreeMap<PathBuf, (PathBuf, i64)>);

pub fn run_with_host(
    repo: &Repo, spec: RunSpec, host: Option<&dyn RunHost>, on_failure: Option<FailureHook<'_>>,
) -> Result<RunResult> {
    run_impl(repo, spec, host, on_failure, None)
}

/// Keep staged roots alive across checks, without blocking a later check that invokes GC.
/// Only the target compare-and-swap publishes these roots.
#[derive(Default)]
pub struct GateCaches {
    entries: Vec<CacheEntryRecord>,
    _pin: Option<layr_core::repo::RunPin>,
}

impl GateCaches {
    pub fn run(&mut self, repo: &Repo, spec: RunSpec) -> Result<RunResult> {
        run_impl(repo, spec, None, None, Some(self))
    }

    pub fn roots(&self) -> Vec<WarmCacheAttach> {
        self.entries.iter().map(CacheEntryRecord::warm_root).collect()
    }

    fn stage(&mut self, repo: &Repo, entries: Vec<CacheEntryRecord>) -> Result<()> {
        let pin = repo.pin_cache_trees(&entries.iter().map(|c| c.tree_id).collect::<Vec<_>>())?;
        *self = Self { entries, _pin: Some(pin) };
        Ok(())
    }
}

fn run_impl(
    repo: &Repo, mut spec: RunSpec, host: Option<&dyn RunHost>, on_failure: Option<FailureHook<'_>>,
    gate: Option<&mut GateCaches>,
) -> Result<RunResult> {
    let commit_oid = repo
        .resolve_single_rev(spec.line_context.as_deref(), "main", &spec.rev)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{}'", spec.rev))?;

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
    if let Some(name) = &spec.check_name && !explicit_cmd_override {
        let mut cfg = if let Some(base) = &spec.preview {
            repo.load_effective_config_at_commit(Some(base))?
        } else if let Some(target) = &spec.trusted_config_ref {
            repo.load_trusted_gate_config(target)?
        } else {
            repo.load_effective_config_at_commit(Some(&commit_oid))?
        };
        let decl = cfg.checks.remove(name)
            .ok_or_else(|| anyhow!("check '{name}' not defined in layr.toml or project config"))?;
        if decl.command.trim().is_empty() { bail!("check '{name}' has no command in the selected configuration"); }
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

    if spec.preview.is_some() && spec.on_peer.is_some() { bail!("preview cannot run a remote check"); }
    if (spec.work || spec.job.as_ref().is_some_and(|j| j.notify.is_some())) && spec.on_peer.is_some() { bail!("--work and --bg cannot run a remote check"); }
    if let Some(ref remote_name) = spec.on_peer {
        // Peer saves are immediate. A remote check cannot join the local gate transaction.
        if gate.is_some() && spec.save_caches {
            eprintln!("warning: remote check on '{remote_name}' cannot publish caches with the local merge");
            spec.save_caches = false;
        }
        return run_on_remote_peer(repo, &commit_oid, remote_name, &spec);
    }

    run_local(repo, &commit_oid, &spec, declared_check.as_ref(), explicit_cmd_override, host, on_failure, gate)
}

fn run_local(
    repo: &Repo,
    commit_oid: &str,
    spec: &RunSpec,
    declared_check: Option<&layr_core::CheckDecl>,
    explicit_cmd_override: bool,
    host: Option<&dyn RunHost>,
    on_failure: Option<FailureHook<'_>>,
    gate: Option<&mut GateCaches>,
) -> Result<RunResult> {
    let publish = !spec.work && spec.preview.is_none();
    let line = spec.line_context.as_deref();
    let job = spec.job.as_deref();
    // A differential run supplies an already pinned subset. Never rescan
    // the live line to reconstruct a probe or switch HEAD between probes.
    let pinned = job.and_then(|j| j.work.get());
    let transient = pinned.is_some() && job.is_some_and(|j| j.transient);
    if let Some(input) = pinned && (!spec.work || input.layer_heads.get("main").map(String::as_str) != Some(commit_oid)) {
        bail!("input_changed: comparison base moved");
    }
    let mut work = (spec.work && pinned.is_none())
        .then(|| repo.capture_work_tree(line.context("--work requires a line")?, commit_oid)).transpose()?;
    let work_slot_src = if spec.work && spec.preview.is_none() && !transient && !spec.isolate_work_cache && host.is_none() {
        line.and_then(|n| repo.get_line(n).ok().flatten()).map(|l| (l.name.clone(), l.storage_key().to_string()))
    } else { None };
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
    if spec.sandbox.no_private { layer_heads.clear(); }
    layer_heads.insert("main".into(), commit_oid.into());
    let _revision = if frozen.is_none() { Some(repo.pin_run_input(tree.clone(), layer_heads.clone())?) } else { None };
    // A queued job may be cancelled before it ever acquires the machine lease.
    let work = if let Some(job) = job && let Some(mut input) = work.take() {
        input.layer_heads.clone_from(&layer_heads);
        job.work.set(input).map_err(|_| anyhow!("duplicate run input"))?;
        job.work.get()
    } else { pinned.or(work.as_ref()) };
    if let Some(ready) = job.and_then(|j| j.notify) {
        ready(serde_json::json!({"state":"queued", "id":run_id, "tree":tree, "commit_oid":commit_oid}));
    }
    let mut extra = layer_heads.clone();
    extra.remove("main");
    let check = declared_check.filter(|d| d.tools.is_some()).map(|d| (d, check_environment(repo, spec)));
    let can_reuse = publish && !spec.keep_workspace && !spec.save_caches
        && declared_check.is_none_or(|d| d.artifacts.is_empty() && d.metrics.is_none());
    let reuse = |fp: &Option<Fingerprints>| {
        if can_reuse && let (Some(name), Some(decl), Some(key)) = (&spec.check_name, declared_check, fp) {
            return try_reuse_unchanged_check(repo, commit_oid, name, decl, &spec.command, &key.strict);
        }
        Ok(None)
    };
    let finish = |mut result: RunResult, fp: Option<Fingerprints>| -> Result<RunResult> {
        if transient { return Ok(result); }
        let freshness = match line.filter(|_| !spec.sandbox.no_private)
            .map(|name| repo.matches_work_tree(name, &tree, &layer_heads)) {
            Some(Ok(true)) => "current", Some(Ok(false)) => "stale", _ => "unknown",
        };
        let mode = match (result.skipped_unchanged, spec.lease) {
            (true, _) | (_, LeaseMode::Disabled) => "none",
            (_, LeaseMode::Exclusive) => "exclusive", _ => "shared",
        };
        result.run = Some(layr_api::RunInfo {
            id: run_id.clone(), tree: tree.clone(), kind: if spec.work { "work" } else if spec.preview.is_some() { "preview" } else { "commit" }.into(),
            snapshot: blake3::hash(&serde_json::to_vec(&(&tree, &layer_heads))?).to_hex().to_string(),
            lease: mode.into(), freshness: freshness.into(),
            comparison_fingerprint: fp.as_ref().and_then(|f| f.comparison.clone()),
            fingerprint: fp.map(|f| f.strict),
            cache_save_skipped: !publish && spec.save_caches,
        });
        Ok(result)
    };
    // A clean checkout can supply the same project-local versions before we pay for
    // a lease or materialize caches. Otherwise resolve tools in the frozen workspace.
    if can_reuse && let Some((decl, env)) = &check && !decl.inputs.is_empty() {
        let clean = std::cell::OnceCell::new();
        let fp = check_fingerprint(spec, decl, &extra, env, |bin| {
            let name = line?;
            if spec.sandbox.enabled || !*clean.get_or_init(|| repo.matches_work_tree(name, &tree, &layer_heads).unwrap_or(false)) { return None; }
            let mut probe = std::process::Command::new(bin);
            probe.current_dir(repo.get_line(name).ok()??.path);
            Some(probe)
        });
        if let Some(hit) = reuse(&fp)? { return finish(hit, fp); }
    }
    let lease = MachineLease::acquire_for(&repo.home, spec.lease, std::env::var(LEASE_TICKET_ENV).ok().as_deref(), job)?;

    // Keep every ephemeral path (including managed links) under the same
    // physical root. The failure snapshot verifies exact link targets.
    let repo = &Repo { project_dir: repo.project_dir.canonicalize()?, ..repo.clone() };
    let runs_dir = repo.project_dir.join("runs");
    fs::create_dir_all(&runs_dir)?;
    let run_lock_path = runs_dir.join(format!(".{run_id}.lock"));
    let run_lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&run_lock_path)?;
    run_lock.try_lock().with_context(|| format!("acquire per-run lock {}", run_lock_path.display()))?;
    let run_root = runs_dir.join(&run_id);
    fs::create_dir(&run_root)?;
    let mut guard = RunGuard { repo, id: &run_id, root: &run_root, lock_path: run_lock_path, mounted: None, keep: false };

    let ephemeral_line = layr_core::LineRecord {
        name: run_id.clone(),
        path: run_root.to_string_lossy().to_string(),
        mount_kind: "ephemeral".to_string(),
        layer_heads: layer_heads.clone(),
        active_epoch: 0,
        attached_ref: None,
        change_id: layr_core::new_change_id(),
        dirty_paths: work.as_ref().map(|w| w.dirty_paths.clone()).unwrap_or_default(),
        unlanded_paths: Vec::new(),
        storage_id: None,
        is_attached: false,
        created_at: now_unix(),
    };
    let mut effective_sandbox = spec.sandbox.clone();
    #[cfg(unix)]
    let mut mount_dev = None;
    let warn_restore = |report: &layr_cache::MaterializeReport| {
        if let Some(reason) = &report.diagnostic {
            cache_warning(job, format!("cache '{}': {reason}", report.cache_name));
        }
    };
    let mut slot_dirty: std::collections::BTreeSet<String> = ephemeral_line.dirty_paths.iter().cloned().collect();
    let materialized_caches = if let Some(host) = host {
        let git = repo.project_dir.join("git").join(format!("{run_id}.git"));
        let state = repo.project_dir.join("vfs-state").join(&run_id);
        for dir in [&git, &state] {
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(dir)?;
        }
        repo.sync_workspace_git(&git, &git, "main", Some(commit_oid))?;
        let mut warm = layr_cache::prepare_fuse_warm_caches(repo, &run_id, &run_root, Some(commit_oid), now_unix())?;
        warm.managed_links.insert(".git".into(), git.to_string_lossy().into_owned());
        effective_sandbox.extra_rw_paths.push(git);
        effective_sandbox.extra_ro_paths.extend([repo.pool.git_objects_dir(), repo.git_packs_dir()]);
        guard.mounted = Some(host);
        let mounted = host.mount(repo, &ephemeral_line, &mut warm);
        #[cfg(unix)]
        if mounted.is_err() && !host.live(repo, &run_id) {
            use std::os::unix::fs::MetadataExt;
            if run_root.metadata()?.dev() == runs_dir.metadata()?.dev() { guard.mounted = None; }
        }
        mounted?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dev = run_root.metadata()?.dev();
            if dev == runs_dir.metadata()?.dev() { bail!("FUSE mount '{run_id}' did not attach a distinct kernel mount"); }
            mount_dev = Some(dev);
        }
        if let Some(input) = work {
            repo.apply_work_tree(&ephemeral_line, input)?;
            warm.bump_paths.extend(input.dirty_paths.iter().cloned());
        }
        warm.finish_mount(repo, &run_id, &run_root, Some(commit_oid))?;
        warm.reports.iter().for_each(warn_restore);
        warm.cache_dirs
    } else {
        repo.materialize_line_layers(&ephemeral_line)?;
        repo.sync_workspace_git(&run_root, &run_root.join(".git"), "main", Some(commit_oid))?;
        if let Some(input) = work { repo.apply_work_tree(&ephemeral_line, input)?; }
        let mut dirs = Vec::new();
        let config = match &spec.preview {
            Some(target) => repo.load_effective_config_at_commit(Some(target))?,
            None => repo.load_effective_config(Some(&run_root))?,
        };
        let mut batch = layr_cache::store::RestoreBatch::for_snapshot(&ephemeral_line);
        for (name, decl) in config.caches {
            let staged = gate.as_ref().map_or(&[][..], |g| g.entries.as_slice());
            let slot_rep = if let Some((_, ref sk)) = work_slot_src {
                let (_, key) = CacheManager::work_slot_key(commit_oid, spec.sandbox.no_private, &name);
                CacheManager::restore_work_slot(repo, sk, &key, &ephemeral_line, &name, &decl, commit_oid, &run_root, &mut batch, &mut slot_dirty)?
            } else { None };
            let report = match slot_rep {
                Some(r) => r,
                None => CacheManager::restore_for_batch(repo, &ephemeral_line, &name, &decl, staged, &mut batch)?,
            };
            batch.include(&decl, &report);
            warn_restore(&report);
            dirs.push((name, decl, report.native_dir));
        }
        batch.finish(&run_root);
        dirs
    };

    // Directory-only ignore rules miss symlinks. Scope literal exclusions to this run's Git dir.
    if !materialized_caches.is_empty() {
        let info = run_root.join(".git/info");
        fs::create_dir_all(&info)?;
        let mut rules = String::new();
        for (_, decl, _) in &materialized_caches {
            if decl.path.contains(['\n', '\r']) { continue; }
            let path = decl.path.trim_end_matches('/').replace('\\', "\\\\")
                .replace('*', "\\*").replace('?', "\\?").replace('[', "\\[").replace(' ', "\\ ");
            rules.push_str(&format!("/{path}\n"));
        }
        std::io::Write::write_all(&mut fs::File::create_new(info.join("exclude"))?, rules.as_bytes())?;
    }

    // Capture pre-exec file metadata of clean tracked files before invoking the command so
    // post-exec mutation detection has zero false positives on cold starts and catches `touch -r` / deletes.
    let pre_exec_tracked: Option<Vec<(String, layr_objects::GitOid, Option<(u64, u64, u64, i64, i64, i64, i64)>)>> =
        if work_slot_src.is_some() && !spec.keep_workspace && !materialized_caches.is_empty() {
            repo.committed_source_blobs(commit_oid).ok().map(|blobs| {
                blobs.into_iter().filter(|(rel, _)| !slot_dirty.contains(rel)).map(|(rel, oid)| {
                    let st = fs::symlink_metadata(run_root.join(&rel)).ok().filter(|m| m.is_file()).map(file_stat_tuple);
                    (rel, oid, st)
                }).collect()
            })
        } else { None };

    let pre_exec_sec = now_unix();
    let started = Instant::now();
    if effective_sandbox.enabled {
        // Allow writes into materialized native cache directories linked into the workspace
        for (_, _, native_dir) in &materialized_caches {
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
    let fp = check.as_ref().and_then(|(decl, env)| check_fingerprint(spec, decl, &extra, env, |bin| {
        let mut probe = build_sandboxed_command(bin, &[], &run_root, &repo.home, &effective_sandbox).ok()?;
        probe.current_dir(&run_root);
        Some(probe)
    }));
    if let Some(hit) = reuse(&fp)? { return finish(hit, fp); }
    if fp.is_none() && let Some((decl, _)) = &check {
        cache_warning(job, format!("toolchain_unavailable: cannot verify declared tools [{}]", decl.tools.as_deref().unwrap_or_default().join(", ")));
    }
    let mut cmd = build_sandboxed_command(
        &spec.command[0],
        &spec.command[1..],
        &run_root,
        &repo.home,
        &effective_sandbox,
    )?;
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
    let (exit_code, stdout, stderr) = if let Some(job) = job {
        (job.execute(&mut cmd)?, String::new(), String::new())
    } else {
        let output = cmd.output().with_context(|| format!("execute {:?}", spec.command))?;
        (exit_code(output.status), String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned())
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    // Refuse to publish results from a detached or replaced mount.
    if let Some(host) = host {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if run_root.metadata().ok().map(|m| m.dev()) != mount_dev { bail!("FUSE mount '{run_id}' changed during execution"); }
        }
        if !host.live(repo, &run_id) { bail!("FUSE mount '{run_id}' detached during execution"); }
    }
    if exit_code != 0 && let Some(hook) = on_failure {
        // Use the mounts prepared before execution, even if the command edited layr.toml.
        let mut managed: BTreeMap<_, _> = materialized_caches.iter()
            .map(|(_, decl, dir)| (run_root.join(&decl.path), (dir.clone(), cutoff))).collect();
        if host.is_some() {
            managed.insert(run_root.join(".git"), (repo.project_dir.join("git").join(format!("{run_id}.git")), 0));
        }
        hook(&run_root, spec, exit_code, &managed);
    }

    if let Some((ref src_name, ref src_sk)) = work_slot_src
        && !spec.keep_workspace
        && !materialized_caches.is_empty()
        && let Some(tracked) = pre_exec_tracked
    {
        for (rel, expected_oid, pre) in tracked {
            let p = run_root.join(&rel);
            let post = fs::symlink_metadata(&p).ok().filter(|m| m.is_file()).map(file_stat_tuple);
            let unchanged = match (pre, post) {
                (Some(a), Some(b)) if a == b => {
                    // Anchor ctime window to pre-exec time so an early same-second edit + `touch -r`
                    // followed by a long build still verifies its blob hash.
                    pre_exec_sec > a.5 + 1 || layr_objects::hash_git_blob_file(&p, b.2).is_ok_and(|(o, _)| o == expected_oid)
                }
                _ => false,
            };
            if !unchanged { slot_dirty.insert(rel); }
        }
        for (name, decl, dir) in &materialized_caches {
            let (pfx, key) = CacheManager::work_slot_key(commit_oid, spec.sandbox.no_private, name);
            let _ = CacheManager::save_work_slot(
                repo, &pfx, &key, src_name, src_sk, commit_oid, decl, dir, &run_root, &slot_dirty, exit_code,
            );
        }
    }

    let mut saved_caches = Vec::new();
    let mut cache_failed = false;
    // A preview can stage inputs for the next check but never publishes a root.
    let stage = spec.preview.is_some() && gate.is_some();
    if exit_code == 0 && spec.save_caches && (publish || stage) && !materialized_caches.is_empty() {
        let protected = gate.is_some();
        let save = || -> Result<()> {
            let barrier = Repo::snapshot_barrier(&repo.home)?;
            barrier.lock_shared()?;
            let entries = materialized_caches.iter().map(|(name, decl, dir)| {
                CacheManager::stage_cache(repo, commit_oid, name, dir, &decl.adapter,
                    &PlatformKey::for_workspace(&decl.adapter, &run_root), Some(&run_root))
            }).collect::<Result<Vec<_>>>()?;
            if let Some(gate) = gate {
                gate.stage(repo, entries)?;
            } else {
                CacheManager::record_entries(repo, &entries)?;
                saved_caches = entries;
            }
            Ok(())
        };
        if let Err(err) = save() {
            if protected { return Err(err.context("check passed, but staging its caches failed")); }
            cache_failed = true;
            cache_warning(job, format!("cache save failed: {err:#}"));
        }
    }

    // Record signed `Attachment(kind="check")` if this was a named check
    let mut check_attachment_id = None;
    if publish && let Some(ref check_name) = spec.check_name {
        let barrier = Repo::snapshot_barrier(&repo.home)?;
        barrier.lock_shared()?;
        let log_blob = match job {
            Some(job) => job.store(repo),
            None => Some(repo.pool.put_blob(combined_log(&stdout, &stderr).as_bytes())?),
        };
        let mut payload = serde_json::json!({
            "check": check_name,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "command": spec.command,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        });
        if host.is_some() { payload["vfs"] = "linux-fuse3".into(); }
        if let Some(fp) = &fp {
            payload["check_fingerprint"] = serde_json::Value::String(fp.strict.clone());
        }
        if explicit_cmd_override {
            payload["explicit_override"] = serde_json::Value::Bool(true);
        }
        let att = attach_with_blobs(
            repo,
            "commit",
            commit_oid,
            AttachmentKind::Check,
            payload,
            log_blob.into_iter().collect(),
        )?;
        check_attachment_id = Some(att.id);
    }

    if let Some((job, decl)) = outputs
        && let Err(e) = job.collect(repo, &run_root, decl, lease.capacity()) {
        eprintln!("warning: cannot collect run outputs: {e:#}");
    }
    let workspace_path = if spec.keep_workspace {
        fs::write(runs_dir.join(format!(".{run_id}.keep")), b"1")?;
        guard.keep = true;
        Some(run_root.to_string_lossy().into_owned())
    } else { None };

    let mut result = finish(RunResult {
        run: None,
        commit_oid: commit_oid.to_string(),
        exit_code,
        stdout,
        stderr,
        duration_ms,
        runner_peer: repo.global_cfg.peer.id.clone(),
        workspace_path,
        check_attachment_id,
        saved_caches,
        skipped_unchanged: false,
        reused_from_commit: None,
    }, fp)?;
    if cache_failed && let Some(info) = &mut result.run { info.cache_save_skipped = true; }
    Ok(result)
}

fn cache_warning(job: Option<&Job>, message: String) {
    if job.is_none_or(|j| j.relay.is_some()) { eprintln!("warning: {message}"); }
    if let Some(job) = job { job.cache_warnings.lock().unwrap().push(message); }
}

fn run_on_remote_peer(
    repo: &Repo,
    commit_oid: &str,
    remote_name: &str,
    spec: &RunSpec,
) -> Result<RunResult> {
    if spec.sandbox.enabled
        || spec.sandbox.no_private
        || spec.sandbox.no_network
        || spec.lease != LeaseMode::default()
    {
        bail!(
            "remote execution (`--on {remote_name}`) does not support --sandbox, --no-net, --no-private, --exclusive, or --slots; run locally or omit unsupported isolation flags"
        );
    }
    let remote_cfg = repo
        .global_cfg
        .remotes
        .get(remote_name)
        .ok_or_else(|| anyhow!("remote peer '{remote_name}' not configured in ~/.layr/config.toml"))?;
    let base_url = match RemoteTransport::parse(&remote_cfg.url)? {
        RemoteTransport::Peer { base_url } | RemoteTransport::LayrCloud { base_url } => base_url,
        other => bail!("remote '{remote_name}' ({other:?}) does not support `layr run --on`"),
    };

    // Push missing delta objects & commit metadata to the target peer first!
    let _ = sync_push(repo, remote_name, Some(false))?;

    let client = PeerClient::new(base_url, repo.global_cfg.peer.clone())?;
    let req = RemoteRunRequest {
        project: repo.project.clone(),
        commit_oid: commit_oid.to_string(),
        layers: BTreeMap::new(),
        command: spec.command.clone(),
        check_name: spec.check_name.clone(),
        env: spec.env.clone(),
        save_caches: spec.save_caches,
        requester_peer_id: Some(repo.global_cfg.peer.id.clone()),
    };
    let resp = client.remote_run_blocking(&repo.project, &req)?;

    // Import signed check attachment returned by the runner peer!
    let mut check_attachment_id = None;
    if let Some(att) = resp.check_attachment {
        check_attachment_id = Some(att.id.clone());
        repo.db.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO attachments(id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    att.id,
                    att.target_kind,
                    att.target_id,
                    att.kind,
                    att.author_peer,
                    att.signature,
                    att.payload_json,
                    serde_json::to_string(&att.blobs)?,
                    att.created_at
                ],
            )?;
            Ok(())
        })?;
    }

    let import = || -> Result<Vec<CacheEntryRecord>> {
        if !spec.save_caches || resp.exit_code != 0 { return Ok(Vec::new()); }
        let entries = resp.updated_caches.into_iter().map(|ce| {
            if ce.commit_oid != commit_oid { bail!("remote cache belongs to another commit"); }
            Ok(CacheEntryRecord {
                commit_oid: ce.commit_oid, cache_name: ce.cache_name,
                os: ce.os, arch: ce.arch, toolchain: ce.toolchain,
                tree_id: ObjectId::from_hex(&ce.tree_id)?, baseline_mtime: ce.baseline_mtime,
                bytes: ce.bytes, created_at: ce.created_at, last_used_at: ce.last_used_at,
            })
        }).collect::<Result<Vec<_>>>()?;
        CacheManager::record_entries(repo, &entries)?;
        Ok(entries)
    };
    let saved_caches = import().unwrap_or_else(|err| {
        cache_warning(spec.job.as_deref(), format!("cache save failed: {err:#}"));
        Vec::new()
    });

    Ok(RunResult {
        run: None,
        commit_oid: commit_oid.to_string(),
        exit_code: resp.exit_code,
        stdout: resp.stdout,
        stderr: resp.stderr,
        duration_ms: resp.duration_ms,
        runner_peer: resp.runner_peer_id,
        workspace_path: None,
        check_attachment_id,
        saved_caches,
        skipped_unchanged: false,
        reused_from_commit: None,
    })
}

/// Build the `RemoteRunHandler` callback injected into `layr-net`'s `PeerServer`
/// so any `layr peer serve` node handles `layr run --on <peer>` requests!
pub fn build_remote_run_handler(home: PathBuf) -> RemoteRunHandler {
    Arc::new(move |req: RemoteRunRequest| -> Result<RemoteRunResponse> {
        let repo = Repo::open(&home, &req.project)
            .or_else(|_| Repo::init(&home, &req.project))?;
        let mut clean_env = req.env.clone();
        clean_env.remove(LEASE_TICKET_ENV);
        let spec = RunSpec {
            job: None, work: false, preview: None,
            rev: req.commit_oid.clone(),
            line_context: None,
            trusted_config_ref: None,
            command: req.command.clone(),
            check_name: req.check_name.clone(),
            on_peer: None,
            save_caches: req.save_caches,
            keep_workspace: false,
            env: clean_env,
            sandbox: SandboxPolicy::default(),
            lease: LeaseMode::default(),
            isolate_work_cache: false,
        };
        let res = run_local(&repo, &req.commit_oid, &spec, None, false, None, None, None)?;
        let check_attachment = if let Some(ref att_id) = res.check_attachment_id {
            repo.db.read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, target_kind, target_id, kind, author_peer, signature, payload_json, blobs_json, created_at
                     FROM attachments WHERE id = ?1",
                )?;
                let mut rows = stmt.query(params![att_id])?;
                if let Some(r) = rows.next()? {
                    let bs: String = r.get(7)?;
                    Ok(Some(layr_net::AttachmentRecord {
                        id: r.get(0)?,
                        target_kind: r.get(1)?,
                        target_id: r.get(2)?,
                        kind: r.get(3)?,
                        author_peer: r.get(4)?,
                        signature: r.get(5)?,
                        payload_json: r.get(6)?,
                        blobs: serde_json::from_str(&bs).unwrap_or_default(),
                        created_at: r.get(8)?,
                    }))
                } else {
                    Ok(None)
                }
            })?
        } else {
            None
        };
        let updated_caches = res
            .saved_caches
            .into_iter()
            .map(|c| layr_net::CacheEntryRecord {
                commit_oid: c.commit_oid,
                cache_name: c.cache_name,
                os: c.os,
                arch: c.arch,
                toolchain: c.toolchain,
                tree_id: c.tree_id.to_hex(),
                baseline_mtime: c.baseline_mtime,
                bytes: c.bytes,
                created_at: c.created_at,
                last_used_at: c.last_used_at,
            })
            .collect();
        Ok(RemoteRunResponse {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            duration_ms: res.duration_ms,
            runner_peer_id: res.runner_peer,
            check_attachment,
            updated_caches,
        })
    })
}

/// Preserve abnormal termination for both streaming jobs and captured output.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(128)
}

/// Thin binary-search `bisect` driver built directly on top of `Workspace::run` (ADR-0007).
pub fn bisect(
    repo: &Repo,
    good_rev: &str,
    bad_rev: &str,
    command: Vec<String>,
    on_peer: Option<String>,
) -> Result<BisectResult> {
    let good_oid = repo
        .resolve_single_rev(None, "main", good_rev)?
        .ok_or_else(|| anyhow!("cannot resolve good rev '{good_rev}'"))?;
    let bad_oid = repo
        .resolve_single_rev(None, "main", bad_rev)?
        .ok_or_else(|| anyhow!("cannot resolve bad rev '{bad_rev}'"))?;

    if good_oid == bad_oid { bail!("bisect needs distinct good and bad revisions"); }

    // Collect first-parent chain from good..bad (oldest -> newest)
    let mut chain = Vec::new();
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

    enum Probe { Good, Bad, Skip }
    let mut tested = Vec::new();
    let mut verified = false;
    let mut probe = |i: usize| -> Result<Probe> {
        let mut run = |oid: &str| -> Result<i32> {
            let code = run_workspace(repo, RunSpec {
                rev: oid.to_owned(), command: command.clone(), on_peer: on_peer.clone(), ..Default::default()
            })?.exit_code;
            if !(0..128).contains(&code) { bail!("bisect aborted at {oid} (exit {code})"); }
            tested.push((oid.to_owned(), code));
            Ok(code)
        };
        match run(&chain[i])? {
            0 => { verified = true; Ok(Probe::Good) }
            125 => Ok(Probe::Skip),
            // Skipped revisions give no evidence that the command can run.
            126 | 127 if !verified => {
                if let code @ (126 | 127) = run(&good_oid)? {
                    bail!("bisect aborted: good revision returned exit {code}");
                }
                verified = true;
                Ok(Probe::Bad)
            }
            _ => Ok(Probe::Bad),
        }
    };
    let mut lo = 0;
    let mut hi = chain.len() - 1;
    let mut skipped = std::collections::HashSet::new();
    while lo + 1 < hi {
        let target = lo + (hi - lo) / 2;
        let Some(mid) = ((lo + 1)..hi).filter(|i| !skipped.contains(i)).min_by_key(|i| i.abs_diff(target)) else {
            break;
        };
        match probe(mid)? {
            Probe::Good => lo = mid,
            Probe::Bad => hi = mid,
            Probe::Skip => { skipped.insert(mid); }
        }
    }
    // A midpoint already confirmed any earlier upper bound.
    if hi == chain.len() - 1 {
        match probe(hi)? {
            Probe::Good => bail!("bad rev '{bad_rev}' passed the check (exit 0); nothing to bisect"),
            Probe::Skip => bail!("bad rev '{bad_rev}' was skipped (exit 125); cannot confirm first bad commit"),
            Probe::Bad => {}
        }
    }
    if lo + 1 < hi {
        let candidates = chain[lo + 1..=hi].iter().map(|id| layr_core::short_oid(id)).collect::<Vec<_>>();
        bail!("bisect inconclusive: only skipped (exit 125) commits remain; first bad commit could be any of: {}",
            candidates.join(", "));
    }
    Ok(BisectResult { first_bad_oid: chain[hi].clone(), steps: tested.len(), tested })
}

struct QueueTempLineGuard<'a> {
    repo: &'a Repo,
    name: String,
    marker: PathBuf,
}

impl<'a> QueueTempLineGuard<'a> {
    fn create(repo: &'a Repo, name: String, rev: &str) -> Result<Self> {
        let locks_dir = repo.project_dir.join("locks");
        fs::create_dir_all(&locks_dir)?;
        let marker = locks_dir.join(format!(".owned-line-{name}"));
        fs::write(&marker, b"")?;
        if let Err(e) = repo.line_new(&name, Some(rev), None) {
            let _ = fs::remove_file(&marker);
            return Err(e);
        }
        Ok(Self { repo, name, marker })
    }
}

impl Drop for QueueTempLineGuard<'_> {
    fn drop(&mut self) {
        let _ = self.repo.line_delete(&self.name, true);
        let _ = fs::remove_file(&self.marker);
    }
}

fn acquire_queue_drain_lock_and_sweep(repo: &Repo) -> Result<fs::File> {
    let lock_dir = repo.project_dir.join("locks");
    fs::create_dir_all(&lock_dir)?;
    let lock_file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_dir.join("queue-drain.lock"))?;
    lock_file.lock()?;
    // Sweep ONLY temporary lines explicitly marked as queue-owned by a previous crashed drain.
    if let Ok(rd) = fs::read_dir(&lock_dir) {
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if let Some(line_name) = s.strip_prefix(".owned-line-") {
                let _ = repo.line_delete(line_name, true);
                let _ = fs::remove_file(entry.path());
            }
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
        Self { max_parallel: 4, peers: Vec::new() }
    }
}

/// Check cumulative candidates in parallel and land their contiguous green prefix.
pub fn drain_merge_queue_speculative(repo: &Repo, opts: SpeculativeQueueOptions) -> Result<Vec<QueueDrainOutcome>> {
    drain_queue(repo, Some(opts))
}

fn blocked(ch: &layr_collab::ChangeRecord, oid: Option<&str>, reason: String) -> QueueDrainOutcome {
    QueueDrainOutcome {
        change_id: ch.id.clone(), result_oid: oid.map(str::to_owned), reason,
        merged: false, warm_caches_attached: 0, union_merged: Vec::new(),
    }
}

struct QueueCandidate {
    change: layr_collab::ChangeRecord,
    base: Option<String>,
    oid: String,
    union_merged: Vec<layr_core::UnionMerge>,
}

enum Checks {
    Passed(GateCaches),
    Failed(String),
}

impl QueueCandidate {
    fn check(&self, repo: &Repo, checks: &[String], spec: RunSpec, speculative: bool) -> Result<Checks> {
        let mut caches = GateCaches::default();
        for name in checks {
            let result = caches.run(repo, RunSpec {
                rev: self.oid.clone(),
                trusted_config_ref: Some(self.change.target_ref.clone()),
                check_name: Some(name.clone()),
                save_caches: true,
                ..spec.clone()
            })?;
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
            change_id: ch.id.clone(), result_oid: Some(self.oid.clone()), merged: true,
            warm_caches_attached: caches.len(), reason: format!("{prefix}merged atomically with warm caches"),
            union_merged: self.union_merged.clone(),
        })
    }
}

fn check_wave(
    repo: &Repo, wave: &[QueueCandidate], checks: &[String], opts: &SpeculativeQueueOptions,
) -> Vec<Result<Checks>> {
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(wave.len());
        let mut peers = opts.peers.iter().cycle();
        for candidate in wave {
            let on_peer = peers.next().cloned();
            let lease = if on_peer.is_some() {
                LeaseMode::default()
            } else {
                LeaseMode::Shared { slots: Some(opts.max_parallel.max(1)) }
            };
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
    let mut pending = std::collections::VecDeque::from(list_changes(repo, Some(ChangeStatus::Queued))?);
    let mut outcomes = Vec::new();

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

            let result = if let Some(exp) = &ch.expected_target_oid && base.as_ref() != Some(exp) {
                let what = if speculative { "wave base".into() } else { format!("current '{target}'") };
                let actual = base.as_deref().unwrap_or("<missing>");
                Err(format!("expected target OID {exp} does not match {what} ({actual}); target untouched"))
            } else {
                let prefix = if speculative { "_spec" } else { "_queue" };
                let name = format!("{prefix}-{}", uuid::Uuid::now_v7().simple());
                let line = QueueTempLineGuard::create(repo, name, &ch.head_oid)?;
                let action = if speculative { "speculative rebase" } else { "rebase" };
                let result = match &base {
                    None => match repo.first_conflicted_in_range(&[], &ch.head_oid) {
                        Ok(None) => Ok((ch.head_oid.clone(), Vec::new())),
                        Ok(Some(bad)) => Err(format!("conflicted commit {} in landed range", layr_core::short_oid(&bad))),
                        Err(e) => Err(format!("conflict-range check failed: {e}")),
                    },
                    Some(oid) => match repo.rebase(&line.name, oid) {
                        Ok(rb) if !rb.has_conflicts => match repo.first_conflicted_in_range(&[oid.as_str()], &rb.commit_oid) {
                            Ok(None) => Ok((rb.commit_oid, rb.union_merged)),
                            Ok(Some(bad)) => Err(format!("conflicted commit {} in landed range", layr_core::short_oid(&bad))),
                            Err(e) => Err(format!("conflict-range check failed: {e}")),
                        },
                        Ok(rb) => Err(format!("{action} conflict in {:?}", rb.conflicted_paths)),
                        Err(e) => Err(format!("{action} failed: {e}")),
                    },
                };
                if !speculative && result.is_ok() { local_line = Some(line); }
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

        if wave.is_empty() { continue; }
        let checks = repo.get_protection(&target)?.map(|p| p.checks).unwrap_or_default();
        let results = match &options {
            Some(opts) => check_wave(repo, &wave, &checks, opts),
            None => {
                let spec = RunSpec { line_context: local_line.as_ref().map(|line| line.name.clone()), ..Default::default() };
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
                        if consumed > 0 { break; }
                        if speculative { reopen_if_queued(repo, ch)?; }
                        let gate = if speculative { "gate unsatisfied on live target" } else { "gate unsatisfied" };
                        blocked(ch, Some(&candidate.oid), format!("{gate}: {}", missing.join(", ")))
                    }
                }
            };
            consumed += 1;
            let merged = outcome.merged;
            outcomes.push(outcome);
            if !merged { break; }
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
    use layr_core::RepoConfig;
    use std::path::Path;
    use layr_collab::{open_change, queue_change};
    use layr_core::{CacheDecl, CheckDecl, CommitOptions};
    use layr_net::{pair_with_peer, PeerPairState, PeerServer};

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
        rcfg.caches.insert(
            "target".into(),
            CacheDecl { path: "target".into(), adapter: "none".into(), history: None, limit_gb: None },
        );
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

        let server = rt.block_on(async {
            PeerServer::bind(home_b.clone(), "127.0.0.1:0", Some(pair_state), Some(handler))
                .await
                .unwrap()
        });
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
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("echo pwn > '{}'", forbidden_write.display()),
                ],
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
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("cat '{}'", secret_file.display()),
                ],
                sandbox: sb,
                ..Default::default()
            },
        )
        .unwrap();
        assert_ne!(escape_read.exit_code, 0, "sandbox must block reading host secret!");
        assert!(!escape_read.stdout.contains("TOP_SECRET_HOST_CREDENTIAL"));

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
            CheckDecl {
                command: "sleep 0.15 && test ! -f bad.txt".into(),
                save_caches: false,
                ..Default::default()
            },
        );
        rcfg.save(&main_dir).unwrap();
        fs::write(main_dir.join("base.txt"), "base\n").unwrap();
        let base = repo
            .commit("main", CommitOptions { message: "base".into(), ..Default::default() })
            .unwrap();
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

        let outcomes = drain_merge_queue_speculative(
            &repo,
            SpeculativeQueueOptions { max_parallel: 3, peers: vec![] },
        )
        .unwrap();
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
        let home = std::env::temp_dir().join(format!(
            "layr2-inputs-skip-{}",
            uuid::Uuid::now_v7().simple()
        ));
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
        let c1 = repo
            .commit("main", CommitOptions { message: "c1".into(), ..Default::default() })
            .unwrap();
        let c1_oid = c1[0].oid.clone();

        // 1. First run executes the command
        let r1 = run_workspace(
            &repo,
            RunSpec {
                rev: c1_oid.clone(),
                check_name: Some("rust-unit".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r1.exit_code, 0);
        assert!(!r1.skipped_unchanged);
        assert_eq!(fs::read_to_string(&counter_file).unwrap().lines().count(), 1);

        // 2. Docs-only commit on feature line (does NOT match `src/**/*.rs` or `Cargo.toml`) -> skipped!
        repo.protect_ref("refs/heads/main", vec!["rust-unit".into()], false).unwrap();
        let feat = repo.line_new("feat-docs", Some(&c1_oid), None).unwrap();
        let feat_dir = PathBuf::from(&feat.path);
        fs::write(feat_dir.join("README.md"), "v2 docs only\n").unwrap();
        let c2 = repo
            .commit("feat-docs", CommitOptions { message: "docs".into(), ..Default::default() })
            .unwrap();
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
        assert_eq!(
            check_merge_gate(&repo, "refs/heads/main", &c2_oid, None).unwrap(),
            vec!["check:rust-unit".to_string()]
        );

        // 2b. Record a verified failure for the same check under a different fingerprint on c2 ->
        //     rerunning rust-unit on c2 MUST NOT reuse c1's older pass!
        let _ = layr_collab::attach_with_blobs(
            &repo, "commit", &c2_oid, layr_collab::AttachmentKind::Check,
            serde_json::json!({ "check": "rust-unit", "exit_code": 1, "check_fingerprint": "other-fp" }),
            Vec::new(),
        ).unwrap();
        let r2_after_fail = run_workspace(
            &repo,
            RunSpec { rev: c2_oid.clone(), line_context: Some("feat-docs".into()), check_name: Some("rust-unit".into()), ..Default::default() },
        ).unwrap();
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
        ).unwrap_err();
        assert!(remote_err.to_string().contains("--no-net"), "expected --no-net refusal, got: {remote_err}");

        // 3. Edit `src/lib.rs` (matches `src/**/*.rs`) -> MUST execute fresh!
        fs::write(feat_dir.join("src/lib.rs"), "pub fn a() { 1; }\n").unwrap();
        let c3 = repo
            .commit("feat-docs", CommitOptions { message: "edit rs".into(), ..Default::default() })
            .unwrap();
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
            vec!["sh".into(), "-c".into(), "v=$(cat step.txt); [ \"$v\" = good ] && exit 0; [ \"$v\" = skip ] && exit 125; exit 1".into()],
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
        let child_out = build_sandboxed_command("sh", &["-c".into(), "printf %s \"$LAYR_HOME\"".into()], &main_dir, &repo.home, &SandboxPolicy::default())
            .unwrap().output().unwrap();
        assert_eq!(String::from_utf8_lossy(&child_out.stdout), repo.home.to_string_lossy());
        let env_run = run_workspace(&repo, RunSpec {
            rev: c_good.clone(), line_context: Some("dev".into()),
            command: vec!["sh".into(), "-c".into(), "printf '%s|%s|%s' \"$LAYR_HOME\" \"${LAYR_PROJECT:-}\" \"${LAYR_LINE:-}\"".into()],
            ..Default::default()
        }).unwrap();
        assert_eq!(env_run.stdout, format!("{}||", repo.home.display()));

        let _ = fs::remove_dir_all(&home);
    }
}
