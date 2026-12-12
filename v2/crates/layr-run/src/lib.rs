//! Unified ephemeral `Workspace::run`, `bisect`, `--on <peer>` LAN offload,
//! and automated `drain_merge_queue` with Atomic Merge-with-Warm-Cache (ADR-0006, ADR-0007).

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
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunResult {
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

fn host_toolchain_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| PlatformKey::for_adapter("cargo").toolchain)
        .as_str()
}

/// Compute a deterministic versioned fingerprint for a declared named check so input-based
/// ancestor reuse only reuses attestations produced under matching command, globs, platform,
/// host toolchain, sandbox policy (including RW/RO/deny paths), visible private-layer heads, and explicit env.
pub fn compute_check_fingerprint(
    check_name: &str,
    command: &[String],
    inputs: &[String],
    sandbox: &SandboxPolicy,
    private_heads: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layr-check-fp-v3\0");
    hasher.update(check_name.as_bytes());
    hasher.update(b"\0os=");
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(b"\0arch=");
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update(b"\0tc=");
    hasher.update(host_toolchain_key().as_bytes());
    for arg in command {
        hasher.update(b"\0arg=");
        hasher.update(arg.as_bytes());
    }
    let mut sorted_inputs = inputs.to_vec();
    sorted_inputs.sort();
    for pat in &sorted_inputs {
        hasher.update(b"\0in=");
        hasher.update(pat.as_bytes());
    }
    hasher.update(b"\0sb=");
    hasher.update(if sandbox.enabled { b"1" } else { b"0" });
    hasher.update(if sandbox.no_private { b"1" } else { b"0" });
    hasher.update(if sandbox.no_network { b"1" } else { b"0" });
    for p in &sandbox.extra_ro_paths {
        hasher.update(b"\0ro=");
        hasher.update(p.to_string_lossy().as_bytes());
    }
    for p in &sandbox.extra_rw_paths {
        hasher.update(b"\0rw=");
        hasher.update(p.to_string_lossy().as_bytes());
    }
    for p in &sandbox.deny_read_paths {
        hasher.update(b"\0deny=");
        hasher.update(p.to_string_lossy().as_bytes());
    }
    for (lname, head_oid) in private_heads {
        hasher.update(b"\0priv=");
        hasher.update(lname.as_bytes());
        hasher.update(b"@");
        hasher.update(head_oid.as_bytes());
    }
    for (k, v) in env {
        hasher.update(b"\0env=");
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
    }
    hex::encode(hasher.finalize().as_bytes())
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
    sandbox: &SandboxPolicy,
    private_heads: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> Result<Option<RunResult>> {
    if decl.inputs.is_empty() {
        return Ok(None);
    }
    let glob_set = compile_input_globs(&decl.inputs)?;
    let expected_fp =
        compute_check_fingerprint(check_name, command, &decl.inputs, sandbox, private_heads, env);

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
                == Some(expected_fp.as_str())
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
    repo: &Repo, mut spec: RunSpec, host: Option<&dyn RunHost>, on_failure: Option<FailureHook<'_>>,
) -> Result<RunResult> {
    let commit_oid = repo
        .resolve_single_rev(spec.line_context.as_deref(), "main", &spec.rev)?
        .ok_or_else(|| anyhow!("cannot resolve revision '{}'", spec.rev))?;

    // If `--check <name>` is passed without explicit command, load command, save_caches, peer,
    // and input globs from effective config (tracked `layr.toml` merged with project config).
    let mut declared_check: Option<CheckDecl> = None;
    let explicit_cmd_override = !spec.command.is_empty();
    if let Some(ref check_name) = spec.check_name {
        if !explicit_cmd_override {
            let rcfg = if let Some(ref tref) = spec.trusted_config_ref {
                repo.load_trusted_gate_config(tref)?
            } else {
                let committed = repo
                    .load_effective_config_at_commit(Some(&commit_oid))
                    .unwrap_or_default();
                if committed.checks.contains_key(check_name) {
                    committed
                } else {
                    let line_rec = repo.get_line(spec.line_context.as_deref().unwrap_or("main"))?;
                    let line_path = line_rec.as_ref().map(|l| PathBuf::from(&l.path));
                    repo.load_effective_config(line_path.as_deref()).unwrap_or_default()
                }
            };
            let decl = rcfg
                .checks
                .get(check_name)
                .ok_or_else(|| anyhow!("check '{check_name}' not defined in layr.toml or project config"))?
                .clone();
            spec.command = vec!["sh".into(), "-c".into(), decl.command.clone()];
            if decl.save_caches {
                spec.save_caches = true;
            }
            if spec.on_peer.is_none() && decl.peer.is_some() {
                spec.on_peer = decl.peer.clone();
            }
            declared_check = Some(decl);
        }
    }

    if spec.command.is_empty() {
        bail!("no command provided (pass -- <cmd...> or --check <name>)");
    }

    let private_heads = collect_visible_private_heads(repo, spec.sandbox.no_private);

    // Preflight input-based check skip BEFORE acquiring any machine lease or materializing workspace.
    // Never skip when `--keep` or `--save-caches` / `CheckDecl.save_caches` requires fresh artifacts.
    if let (Some(check_name), Some(decl)) = (&spec.check_name, &declared_check)
        && !spec.keep_workspace
        && !spec.save_caches
        && spec.on_peer.is_none()
        && let Some(skipped) = try_reuse_unchanged_check(
            repo,
            &commit_oid,
            check_name,
            decl,
            &spec.command,
            &spec.sandbox,
            &private_heads,
            &spec.env,
        )?
    {
        return Ok(skipped);
    }

    if let Some(ref remote_name) = spec.on_peer {
        return run_on_remote_peer(repo, &commit_oid, remote_name, &spec);
    }

    run_local(repo, &commit_oid, &spec, declared_check.as_ref(), explicit_cmd_override, host, on_failure)
}

fn run_local(
    repo: &Repo,
    commit_oid: &str,
    spec: &RunSpec,
    declared_check: Option<&layr_core::CheckDecl>,
    explicit_cmd_override: bool,
    host: Option<&dyn RunHost>,
    on_failure: Option<FailureHook<'_>>,
) -> Result<RunResult> {
    // Acquire host-local FIFO machine lease BEFORE snapshotting private heads, computing check
    // fingerprint, and materializing workspace/caches (#456) so fingerprint and execution ALWAYS
    // observe the exact same private-layer snapshot!
    let lease = MachineLease::acquire(&repo.home, spec.lease)?;
    let private_heads = collect_visible_private_heads(repo, spec.sandbox.no_private);
    if let (Some(check_name), Some(decl)) = (&spec.check_name, declared_check)
        && !spec.keep_workspace && !spec.save_caches
        && let Some(skipped) = try_reuse_unchanged_check(repo, commit_oid, check_name, decl, &spec.command, &spec.sandbox, &private_heads, &spec.env)?
    {
        drop(lease);
        return Ok(skipped);
    }
    let check_fp_owned = spec.check_name.as_deref().map(|cname| {
        let inputs = declared_check.map(|d| d.inputs.as_slice()).unwrap_or(&[]);
        compute_check_fingerprint(cname, &spec.command, inputs, &spec.sandbox, &private_heads, &spec.env)
    });
    let check_fingerprint = check_fp_owned.as_deref();

    let run_id = format!("run-{}", uuid::Uuid::now_v7().simple());
    let runs_dir = repo.project_dir.join("runs");
    fs::create_dir_all(&runs_dir)?;
    let run_lock_path = runs_dir.join(format!(".{run_id}.lock"));
    let run_lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&run_lock_path)?;
    run_lock.try_lock().with_context(|| format!("acquire per-run lock {}", run_lock_path.display()))?;
    let run_root = runs_dir.join(&run_id);
    fs::create_dir(&run_root)?;
    let mut guard = RunGuard { repo, id: &run_id, root: &run_root, lock_path: run_lock_path, mounted: None, keep: false };

    let mut layer_heads = BTreeMap::new();
    layer_heads.insert(layr_core::MAIN_LAYER.to_string(), commit_oid.to_string());
    layer_heads.extend(private_heads);

    let ephemeral_line = layr_core::LineRecord {
        name: run_id.clone(),
        path: run_root.to_string_lossy().to_string(),
        mount_kind: "ephemeral".to_string(),
        layer_heads,
        active_epoch: 0,
        attached_ref: None,
        change_id: layr_core::new_change_id(),
        dirty_paths: Vec::new(),
        unlanded_paths: Vec::new(),
        storage_id: None,
        is_attached: false,
        created_at: now_unix(),
    };
    let mut effective_sandbox = spec.sandbox.clone();
    #[cfg(unix)]
    let mut mount_dev = None;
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
        warm.finish_mount(repo, &run_id, &run_root, Some(commit_oid))?;
        warm.cache_dirs
    } else {
        repo.materialize_line_layers(&ephemeral_line)?;
        repo.sync_workspace_git(&run_root, &run_root.join(".git"), "main", Some(commit_oid))?;
        let mut dirs = Vec::new();
        for (name, decl) in repo.load_effective_config(Some(&run_root))?.caches {
            let report = CacheManager::restore_declared(repo, &ephemeral_line, &name, &decl)?;
            dirs.push((name, decl, report.symlink_path.canonicalize()?));
        }
        dirs
    };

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
    let mut cmd = build_sandboxed_command(
        &spec.command[0],
        &spec.command[1..],
        &run_root,
        &repo.home,
        &effective_sandbox,
    )?;
    cmd.current_dir(&run_root);
    cmd.env("LAYR_COMMIT", commit_oid);
    cmd.env("LAYR_RUN_ID", &run_id);
    if let Some(tid) = lease.ticket_id() {
        cmd.env(LEASE_TICKET_ENV, tid);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let cutoff = now_unix().saturating_sub(1);
    let output = cmd.output().with_context(|| format!("execute {:?}", spec.command))?;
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
    let exit_code = output.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if exit_code != 0 && let Some(hook) = on_failure {
        // Use the mounts prepared before execution, even if the command edited layr.toml.
        let mut managed: BTreeMap<_, _> = materialized_caches.iter()
            .map(|(_, decl, dir)| (run_root.join(&decl.path), (dir.clone(), cutoff))).collect();
        if host.is_some() {
            managed.insert(run_root.join(".git"), (repo.project_dir.join("git").join(format!("{run_id}.git")), 0));
        }
        hook(&run_root, spec, exit_code, &managed);
    }

    // Save warm caches on exit 0 when requested.
    let mut saved_caches = Vec::new();
    if exit_code == 0 && spec.save_caches {
        for (cname, decl, native_dir) in &materialized_caches {
            if native_dir.is_dir() {
                let platform = PlatformKey::for_adapter(&decl.adapter);
                if let Ok(entry) = CacheManager::save_cache(repo, commit_oid, cname, native_dir, &decl.adapter, &platform) {
                    saved_caches.push(entry);
                }
            }
        }
    }

    // Record signed `Attachment(kind="check")` if this was a named check
    let mut check_attachment_id = None;
    if let Some(ref check_name) = spec.check_name {
        let log_blob = repo.pool.put_blob(combined_log(&stdout, &stderr).as_bytes())?;
        let mut payload = serde_json::json!({
            "check": check_name,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "command": spec.command,
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        });
        if host.is_some() { payload["vfs"] = "linux-fuse3".into(); }
        if let Some(fp) = check_fingerprint {
            payload["check_fingerprint"] = serde_json::Value::String(fp.to_string());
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
            vec![log_blob],
        )?;
        check_attachment_id = Some(att.id);
    }

    let workspace_path = if spec.keep_workspace {
        fs::write(runs_dir.join(format!(".{run_id}.keep")), b"1")?;
        guard.keep = true;
        Some(run_root.to_string_lossy().into_owned())
    } else { None };

    Ok(RunResult {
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
    })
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

    // Import warm cache index records produced on the runner peer!
    let mut saved_caches = Vec::new();
    for ce in resp.updated_caches {
        if let Ok(tid) = ObjectId::from_hex(&ce.tree_id) {
            repo.db.write(|tx| {
                tx.execute(
                    "INSERT INTO cache_entries(commit_oid, cache_name, os, arch, toolchain, tree_id, baseline_mtime, bytes, created_at, last_used_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(commit_oid, cache_name, os, arch, toolchain)
                     DO UPDATE SET tree_id=excluded.tree_id, baseline_mtime=excluded.baseline_mtime, bytes=excluded.bytes, last_used_at=excluded.last_used_at",
                    params![
                        ce.commit_oid,
                        ce.cache_name,
                        ce.os,
                        ce.arch,
                        ce.toolchain,
                        ce.tree_id,
                        ce.baseline_mtime,
                        ce.bytes as i64,
                        ce.created_at,
                        ce.last_used_at
                    ],
                )?;
                Ok(())
            })?;
            saved_caches.push(CacheEntryRecord {
                commit_oid: ce.commit_oid,
                cache_name: ce.cache_name,
                os: ce.os,
                arch: ce.arch,
                toolchain: ce.toolchain,
                tree_id: tid,
                baseline_mtime: ce.baseline_mtime,
                bytes: ce.bytes,
                created_at: ce.created_at,
                last_used_at: ce.last_used_at,
            });
        }
    }

    Ok(RunResult {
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
        };
        let res = run_local(&repo, &req.commit_oid, &spec, None, false, None, None)?;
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

    let mut lo = 0usize;
    let mut hi = chain.len() - 1;
    let mut bad_confirmed = false;
    let mut tested = Vec::new();
    let mut skipped: std::collections::HashSet<usize> = std::collections::HashSet::new();
    while lo + 1 < hi {
        let mid_target = lo + (hi - lo) / 2;
        let pick = ((lo + 1)..hi)
            .filter(|idx| !skipped.contains(idx))
            .min_by_key(|idx| idx.abs_diff(mid_target));
        let Some(mid) = pick else {
            break;
        };
        let oid = chain[mid].clone();
        let res = run_workspace(
            repo,
            RunSpec {
                rev: oid.clone(),
                command: command.clone(),
                on_peer: on_peer.clone(),
                ..Default::default()
            },
        )?;
        tested.push((oid, res.exit_code));
        if res.exit_code == 125 {
            // Standard `git bisect` protocol: exit 125 means untestable/skip.
            skipped.insert(mid);
        } else if res.exit_code == 0 {
            lo = mid;
        } else {
            hi = mid;
            bad_confirmed = true;
        }
    }
    // If no intermediate commit failed, confirm the bad endpoint actually fails instead of
    // falsely blaming `bad_rev` when the probe command always exits 0 (e.g. `-- true`).
    if !bad_confirmed && hi == chain.len() - 1 {
        let oid = chain[hi].clone();
        let res = run_workspace(
            repo,
            RunSpec {
                rev: oid.clone(),
                command: command.clone(),
                on_peer: on_peer.clone(),
                ..Default::default()
            },
        )?;
        tested.push((oid, res.exit_code));
        if res.exit_code == 0 {
            bail!("bad rev '{bad_rev}' passed the check (exit 0); nothing to bisect");
        }
        if res.exit_code == 125 {
            bail!("bad rev '{bad_rev}' was skipped (exit 125); cannot confirm first bad commit");
        }
    }
    let remaining_skipped: Vec<usize> = ((lo + 1)..hi).filter(|i| skipped.contains(i)).collect();
    if !remaining_skipped.is_empty() {
        let mut candidates: Vec<String> = remaining_skipped
            .iter()
            .map(|&i| layr_core::short_oid(&chain[i]))
            .collect();
        candidates.push(layr_core::short_oid(&chain[hi]));
        bail!(
            "bisect inconclusive: only skipped (exit 125) commits remain; first bad commit could be any of: {}",
            candidates.join(", ")
        );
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

/// Drain the automated merge queue: for each `Queued` `Change`, rebase onto target ref,
/// run all required `protect` checks via `Workspace::run`, verify gate, and advance
/// `target_ref` atomically WITH newly built warm caches (ADR-0006, ADR-0007).
pub fn drain_merge_queue(repo: &Repo) -> Result<Vec<QueueDrainOutcome>> {
    let _drain_lock = acquire_queue_drain_lock_and_sweep(repo)?;
    let queued = list_changes(repo, Some(ChangeStatus::Queued))?;
    let mut outcomes = Vec::new();

    for ch in queued {
        // Verify non-check protection gates (e.g. review approval) BEFORE spawning check runs.
        let non_check_missing = check_non_check_gate(repo, &ch.target_ref, Some(&ch.id))?;
        if !non_check_missing.is_empty() {
            outcomes.push(QueueDrainOutcome {
                change_id: ch.id,
                merged: false,
                result_oid: None,
                warm_caches_attached: 0,
                reason: format!("gate unsatisfied: {}", non_check_missing.join(", ")),
            });
            continue;
        }
        let tmp_line_name = format!("_queue-{}", uuid::Uuid::now_v7().simple());
        let target_head = repo.get_ref("main", &ch.target_ref)?.map(|r| r.target_oid);

        if let Some(ref exp) = ch.expected_target_oid {
            if target_head.as_deref() != Some(exp.as_str()) {
                reopen_if_queued(repo, &ch)?;
                outcomes.push(QueueDrainOutcome {
                    change_id: ch.id,
                    merged: false,
                    result_oid: None,
                    warm_caches_attached: 0,
                    reason: format!(
                        "expected target OID {exp} does not match current '{}' ({}); target untouched",
                        ch.target_ref,
                        target_head.as_deref().unwrap_or("<missing>")
                    ),
                });
                continue;
            }
        }

        // Create queue-owned ephemeral line at change head, rebase onto target head if needed
        let _tmp_guard = QueueTempLineGuard::create(repo, tmp_line_name.clone(), &ch.head_oid)?;
        let candidate_oid = if let Some(ref th) = target_head {
            match repo.rebase(&tmp_line_name, th) {
                Ok(rb) if !rb.has_conflicts => rb.commit_oid,
                other => {
                    drop(_tmp_guard);
                    reopen_if_queued(repo, &ch)?;
                    let reason = match other {
                        Ok(rb) => format!("rebase conflict in {:?}", rb.conflicted_paths),
                        Err(e) => format!("rebase failed: {e}"),
                    };
                    outcomes.push(QueueDrainOutcome { change_id: ch.id, merged: false, result_oid: None, warm_caches_attached: 0, reason });
                    continue;
                }
            }
        } else {
            ch.head_oid.clone()
        };

        // Run all required checks from `protections` via `Workspace::run` (capturing warm caches!)
        let mut collected_caches: Vec<WarmCacheAttach> = Vec::new();
        let mut failed_check: Option<String> = None;
        if let Some(prot) = repo.get_protection(&ch.target_ref)? {
            for req_check in &prot.checks {
                let res = run_workspace(
                    repo,
                    RunSpec {
                        rev: candidate_oid.clone(),
                        line_context: Some(tmp_line_name.clone()),
                        trusted_config_ref: Some(ch.target_ref.clone()),
                        check_name: Some(req_check.clone()),
                        save_caches: true,
                        ..Default::default()
                    },
                )?;
                if res.exit_code != 0 {
                    failed_check = Some(format!("check '{req_check}' exited {}", res.exit_code));
                    break;
                }
                for sc in res.saved_caches {
                    collected_caches.push(WarmCacheAttach {
                        cache_name: sc.cache_name,
                        os: sc.os,
                        arch: sc.arch,
                        toolchain: sc.toolchain,
                        tree_id: sc.tree_id,
                        baseline_mtime: sc.baseline_mtime,
                        bytes: sc.bytes,
                    });
                }
            }
        }
        let _ = repo.line_delete(&tmp_line_name, true);

        if let Some(reason) = failed_check {
            reopen_if_queued(repo, &ch)?;
            outcomes.push(QueueDrainOutcome {
                change_id: ch.id,
                merged: false,
                result_oid: Some(candidate_oid),
                warm_caches_attached: 0,
                reason,
            });
            continue;
        }

        let missing = check_merge_gate(repo, &ch.target_ref, &candidate_oid, Some(&ch.id))?;
        if !missing.is_empty() {
            outcomes.push(QueueDrainOutcome {
                change_id: ch.id,
                merged: false,
                result_oid: Some(candidate_oid),
                warm_caches_attached: 0,
                reason: format!("gate unsatisfied: {}", missing.join(", ")),
            });
            continue;
        }

        let merged_commit = repo
            .get_commit(&candidate_oid)?
            .ok_or_else(|| anyhow!("missing candidate commit {candidate_oid}"))?;
        let count = collected_caches.len();
        match atomic_merge_with_warm_cache_cas(repo, &ch, &merged_commit, Some(target_head.as_deref()), &collected_caches) {
            Ok(()) => outcomes.push(QueueDrainOutcome {
                change_id: ch.id, merged: true, result_oid: Some(candidate_oid), warm_caches_attached: count,
                reason: "merged atomically with warm caches".to_string(),
            }),
            Err(e) => outcomes.push(handle_queue_cas_rejection(repo, &ch, &candidate_oid, e)?),
        }
    }
    Ok(outcomes)
}

fn handle_queue_cas_rejection(
    repo: &Repo,
    ch: &layr_collab::ChangeRecord,
    candidate_oid: &str,
    err: anyhow::Error,
) -> Result<QueueDrainOutcome> {
    let msg = err.to_string();
    if msg.contains("no longer queued") {
        return Ok(QueueDrainOutcome { change_id: ch.id.clone(), merged: false, result_oid: None, warm_caches_attached: 0, reason: format!("land skipped: {msg}") });
    }
    if msg.contains("refusing ") || msg.contains("is immutable") || msg.contains("cannot change existing layer") {
        reopen_if_queued(repo, ch)?;
        return Ok(QueueDrainOutcome { change_id: ch.id.clone(), merged: false, result_oid: Some(candidate_oid.to_string()), warm_caches_attached: 0, reason: msg });
    }
    Err(err)
}

/// Configuration for speculative parallel merge queue draining.
#[derive(Clone, Debug)]
pub struct SpeculativeQueueOptions {
    /// Maximum number of cumulative changes (`C1`, `C1+C2`, `C1+C2+C3`, ...) tested in parallel.
    pub max_parallel: usize,
    /// Optional LAN peers to distribute speculative check runs across (round-robin).
    pub peers: Vec<String>,
}

impl Default for SpeculativeQueueOptions {
    fn default() -> Self {
        Self {
            max_parallel: 4,
            peers: Vec::new(),
        }
    }
}

/// Speculative parallel merge queue:
/// Builds cumulative merge candidates `[C0, C0+C1, C0+C1+C2, ...]` and executes their required
/// `protect` checks **in parallel** (locally or across LAN peers). Lands the longest contiguous
/// green prefix atomically WITH warm caches, rejects any failing change, and automatically re-tests
/// remaining changes cleanly against the newly advanced target ref!
pub fn drain_merge_queue_speculative(
    repo: &Repo,
    opts: SpeculativeQueueOptions,
) -> Result<Vec<QueueDrainOutcome>> {
    let _drain_lock = acquire_queue_drain_lock_and_sweep(repo)?;
    let max_par = opts.max_parallel.max(1);
    let mut all_outcomes = Vec::new();
    let mut pending = list_changes(repo, Some(ChangeStatus::Queued))?;

    while !pending.is_empty() {
        // Group consecutive changes targeting the same ref into one speculative wave.
        let target_ref = pending[0].target_ref.clone();
        let mut wave = Vec::new();
        let mut rest = Vec::new();
        for ch in pending.into_iter() {
            if wave.len() < max_par && ch.target_ref == target_ref && rest.is_empty() {
                wave.push(ch);
            } else {
                rest.push(ch);
            }
        }

        // 1. Build cumulative rebased candidate commits `S0, S1, S2...`, recording each item's
        //    exact base OID `prev_base` for atomic CAS verification on landing.
        let mut cur_base = repo.get_ref("main", &target_ref)?.map(|r| r.target_oid);
        let mut candidates: Vec<(layr_collab::ChangeRecord, Option<String>, String)> = Vec::new();
        let mut wave_tail_deferred = Vec::new();
        let mut hit_conflict = false;

        for ch in wave {
            if hit_conflict {
                wave_tail_deferred.push(ch);
                continue;
            }
            let non_check_missing = check_non_check_gate(repo, &ch.target_ref, Some(&ch.id))?;
            if !non_check_missing.is_empty() {
                all_outcomes.push(QueueDrainOutcome { change_id: ch.id, merged: false, result_oid: None, warm_caches_attached: 0, reason: format!("gate unsatisfied: {}", non_check_missing.join(", ")) });
                continue;
            }
            if let Some(ref exp) = ch.expected_target_oid && cur_base.as_deref() != Some(exp.as_str()) {
                if !candidates.is_empty() {
                    wave_tail_deferred.push(ch);
                } else {
                    reopen_if_queued(repo, &ch)?;
                    all_outcomes.push(QueueDrainOutcome { change_id: ch.id, merged: false, result_oid: None, warm_caches_attached: 0, reason: format!("expected target OID {exp} does not match wave base ({}); target untouched", cur_base.as_deref().unwrap_or("<missing>")) });
                }
                hit_conflict = true;
                continue;
            }
            let prev_base = cur_base.clone();
            let tmp_name = format!("_spec-{}", uuid::Uuid::now_v7().simple());
            let _spec_guard = QueueTempLineGuard::create(repo, tmp_name.clone(), &ch.head_oid)?;
            let cand_oid = if let Some(ref base) = cur_base {
                let res = repo.rebase(&tmp_name, base);
                drop(_spec_guard);
                match res {
                    Ok(rb) if !rb.has_conflicts => rb.commit_oid,
                    other => {
                        if !candidates.is_empty() {
                            wave_tail_deferred.push(ch);
                        } else {
                            reopen_if_queued(repo, &ch)?;
                            let reason = match other {
                                Ok(rb) => format!("speculative rebase conflict in {:?}", rb.conflicted_paths),
                                Err(e) => format!("speculative rebase failed: {e}"),
                            };
                            all_outcomes.push(QueueDrainOutcome { change_id: ch.id, merged: false, result_oid: None, warm_caches_attached: 0, reason });
                        }
                        hit_conflict = true;
                        continue;
                    }
                }
            } else {
                drop(_spec_guard);
                ch.head_oid.clone()
            };
            cur_base = Some(cand_oid.clone());
            candidates.push((ch, prev_base, cand_oid));
        }

        // 2. Run required checks for ALL speculative candidates in parallel!
        let required_checks = repo
            .get_protection(&target_ref)?
            .map(|p| p.checks)
            .unwrap_or_default();

        let home = repo.home.clone();
        let project = repo.project.clone();
        let peers = opts.peers.clone();

        let mut results: Vec<(usize, Result<(bool, Vec<WarmCacheAttach>, String)>)> =
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                for (idx, (ch, _prev_base, cand_oid)) in candidates.iter().enumerate() {
                    let home = home.clone();
                    let project = project.clone();
                    let checks = required_checks.clone();
                    let peer = if peers.is_empty() {
                        None
                    } else {
                        Some(peers[idx % peers.len()].clone())
                    };
                    let ch_id = ch.id.clone();
                    let cand = cand_oid.clone();
                    let tref = target_ref.clone();

                    handles.push((
                        idx,
                        s.spawn(move || -> Result<(bool, Vec<WarmCacheAttach>, String)> {
                            let r = Repo::open(&home, &project)?;
                            let mut caches = Vec::new();
                            for chk in &checks {
                                let res = run_workspace(
                                    &r,
                                    RunSpec {
                                        rev: cand.clone(),
                                        trusted_config_ref: Some(tref.clone()),
                                        check_name: Some(chk.clone()),
                                        on_peer: peer.clone(),
                                        save_caches: true,
                                        lease: LeaseMode::Shared {
                                            slots: Some(opts.max_parallel.max(1)),
                                        },
                                        ..Default::default()
                                    },
                                )?;
                                for c in res.saved_caches {
                                    caches.push(WarmCacheAttach {
                                        cache_name: c.cache_name,
                                        os: c.os,
                                        arch: c.arch,
                                        toolchain: c.toolchain,
                                        tree_id: c.tree_id,
                                        baseline_mtime: c.baseline_mtime,
                                        bytes: c.bytes,
                                    });
                                }
                                if res.exit_code != 0 {
                                    return Ok((
                                        false,
                                        Vec::new(),
                                        format!("speculative check '{chk}' failed (exit {})", res.exit_code),
                                    ));
                                }
                            }
                            let missing = check_merge_gate(&r, &tref, &cand, Some(&ch_id))?;
                            if !missing.is_empty() {
                                return Ok((
                                    false,
                                    Vec::new(),
                                    format!("gate unsatisfied: {}", missing.join(", ")),
                                ));
                            }
                            Ok((true, caches, "speculative wave green".to_string()))
                        }),
                    ));
                }

                handles
                    .into_iter()
                    .map(|(idx, h)| (idx, h.join().unwrap_or_else(|_| Err(anyhow!("worker panicked")))))
                    .collect()
            });
        results.sort_by_key(|(idx, _)| *idx);

        // 3. Land the longest contiguous green prefix; reject the first failing change and re-queue the tail in exact FIFO order!
        let mut retry_prefix = Vec::new();
        let mut failed_idx: Option<usize> = None;
        for (idx, res) in results {
            let (ref ch, ref prev_base, ref cand_oid) = candidates[idx];
            if failed_idx.is_some() {
                retry_prefix.push(ch.clone());
                continue;
            }
            match res {
                Ok((true, caches, _)) => {
                    // Re-verify gate against the LIVE `target_ref` config right before landing:
                    // if an earlier change in this wave modified `layr.toml`, re-queue cleanly!
                    let live_missing = check_merge_gate(repo, &target_ref, cand_oid, Some(&ch.id))?;
                    if !live_missing.is_empty() {
                        if idx > 0 { retry_prefix.push(ch.clone()); } else {
                            reopen_if_queued(repo, &ch)?;
                            all_outcomes.push(QueueDrainOutcome { change_id: ch.id.clone(), merged: false, result_oid: Some(cand_oid.clone()), warm_caches_attached: 0, reason: format!("gate unsatisfied on live target: {}", live_missing.join(", ")) });
                        }
                        failed_idx = Some(idx);
                        continue;
                    }
                    let merged_commit = repo.get_commit(cand_oid)?.ok_or_else(|| anyhow!("missing candidate commit {cand_oid}"))?;
                    let count = caches.len();
                    match atomic_merge_with_warm_cache_cas(repo, ch, &merged_commit, Some(prev_base.as_deref()), &caches) {
                        Ok(()) => {}
                        Err(e) => { all_outcomes.push(handle_queue_cas_rejection(repo, ch, cand_oid, e)?); failed_idx = Some(idx); continue; }
                    }
                    all_outcomes.push(QueueDrainOutcome { change_id: ch.id.clone(), merged: true, result_oid: Some(cand_oid.clone()), warm_caches_attached: count, reason: "speculatively verified & merged atomically with warm caches".to_string() });
                }
                Ok((false, _, reason)) => {
                    reopen_if_queued(repo, &ch)?;
                    all_outcomes.push(QueueDrainOutcome { change_id: ch.id.clone(), merged: false, result_oid: Some(cand_oid.clone()), warm_caches_attached: 0, reason });
                    failed_idx = Some(idx);
                }
                Err(e) => {
                    reopen_if_queued(repo, &ch)?;
                    all_outcomes.push(QueueDrainOutcome { change_id: ch.id.clone(), merged: false, result_oid: Some(cand_oid.clone()), warm_caches_attached: 0, reason: format!("speculative runner error: {e}") });
                    failed_idx = Some(idx);
                }
            }
        }

        // Next wave preserves exact FIFO order: failed-wave tail -> phase-1 deferred -> remaining queue!
        retry_prefix.extend(wave_tail_deferred);
        retry_prefix.extend(rest);
        pending = retry_prefix;
    }

    Ok(all_outcomes)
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
            CacheDecl { path: "target".into(), adapter: "none".into(), history: 3, limit_gb: 10 },
        );
        rcfg.checks.insert(
            "fast".into(),
            CheckDecl {
                command: "mkdir -p target && grep -q 'OK' val.txt && echo built > target/artifact.o".into(),
                save_caches: true,
                peer: None,
                inputs: Vec::new(),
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
                peer: None,
                inputs: Vec::new(),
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
                peer: None,
                inputs: vec!["src/**/*.rs".into(), "Cargo.toml".into()],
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
