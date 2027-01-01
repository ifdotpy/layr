//! Unified v2.3 CLI surface handlers (`new`, `fork`, `close`, `snap`, `undo`, `run`, `review`,
//! `land`, `pull`, `push`, `trust`, `daemon`, `sys`, `git`).
//!
//! Every verb delegates directly to the existing battle-tested `cmd_vcs`, `cmd_collab`,
//! `cmd_net`, `cmd_node`, and `cmd_release` implementations so storage, security, and
//! Git/OCI compatibility remain 100% identical while eliminating legacy command sprawl.

use crate::context::{CliCtx, clip_chars};
use crate::{cmd_collab::*, cmd_net::*, cmd_node::*, cmd_vcs::*, jobs};
use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use layr_node::NodeDaemonConfig;
use layr_node::client::DEFAULT_NODE_SOCKET;
use layr_run::resolve_lease_mode;
use serde_json::{json, to_value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

fn is_remote_source(s: &str) -> bool {
    ["peer://", "layr://", "layr+http://", "s3://", "s3+file://", "http://", "https://", "git://", "ssh://", "file://"]
        .iter()
        .any(|p| s.starts_with(p))
        || layr_core::git_remotes::is_scp_ssh_url(s, true)
}

/// `layr new [src] [name]` — create a new project, import from local Git, or lazily clone a remote.
pub fn cmd_new(
    ctx: &CliCtx,
    src: Option<String>,
    name: Option<String>,
    from_git: Option<PathBuf>,
    full: bool,
    remote_name: String,
    priority: u32,
) -> Result<()> {
    if let Some(git_dir) = from_git {
        return cmd_init(ctx, src.or(name), Some(git_dir));
    }
    match src {
        None => cmd_init(ctx, name, None),
        Some(s) if is_remote_source(&s) => {
            let project = name
                .or_else(|| {
                    s.trim_end_matches('/')
                        .rsplit(['/', ':'])
                        .next()
                        .map(|seg| seg.trim_end_matches(".git").to_string())
                        .filter(|seg| !seg.is_empty())
                })
                .ok_or_else(|| anyhow!("specify a project name: `layr new {s} <project>`"))?;
            cmd_clone(ctx, s, project, !full, remote_name, priority)
        }
        Some(s) => {
            let candidate = Path::new(&s);
            if candidate.join(".git").exists() || candidate.join("HEAD").is_file() {
                cmd_init(ctx, name, Some(candidate.to_path_buf()))
            } else if let Some(proj) = name {
                // `layr new <remote-alias> <project>`
                cmd_clone(ctx, s, proj, !full, remote_name, priority)
            } else {
                cmd_init(ctx, Some(s), None)
            }
        }
    }
}

#[derive(Args, Debug)]
pub struct PushOciArgs {
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub oci_token: Option<String>,
    #[arg(long, default_value = "arm64", hide_short_help = true, help_heading = "Advanced")]
    pub arch: String,
    #[arg(long, default_value = "linux", hide_short_help = true, help_heading = "Advanced")]
    pub os: String,
    #[arg(long = "entrypoint", hide_short_help = true, help_heading = "Advanced")]
    pub entrypoint: Vec<String>,
    #[arg(long = "cmd", hide_short_help = true, help_heading = "Advanced")]
    pub cmd: Vec<String>,
    #[arg(long = "env", hide_short_help = true, help_heading = "Advanced")]
    pub env: Vec<String>,
    #[arg(long, default_value = "/", hide_short_help = true, help_heading = "Advanced")]
    pub workdir: String,
    #[arg(long, default_value = "0:0", hide_short_help = true, help_heading = "Advanced")]
    pub user: String,
}

#[derive(Args, Debug)]
pub struct ImageSpecArgs {
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub remote: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub s3: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub push_oci: Option<String>,
    #[command(flatten)]
    pub oci: PushOciArgs,
}

#[derive(Args, Debug)]
pub struct NodeServeArgs {
    /// Node daemon CoW Unix socket (`node` role)
    #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
    pub socket: PathBuf,
    #[arg(long, default_value = "/mnt/k8s-disks/0/layr")]
    pub data_root: PathBuf,
    #[arg(long, default_value = "/run/layr/mounts")]
    pub mount_root: PathBuf,
    #[arg(long)]
    pub peer: Option<String>,
    #[arg(long)]
    pub s3: Option<String>,
    #[arg(long, default_value_t = 512)]
    pub mem_cache_mb: usize,
    #[arg(long, default_value_t = 1001)]
    pub uid: u16,
    #[arg(long, default_value_t = 1001)]
    pub gid: u16,
    /// Optional TCP address to expose read-only Prometheus `/metrics` and `/health` (`node` role, e.g. `0.0.0.0:9108`)
    #[arg(long)]
    pub metrics_listen: Option<String>,
    /// Block device backend for EROFS/ext4 mounts (`node` role): `auto` (ublk if available else nbd), `ublk`, or `nbd`
    #[arg(long, default_value = "auto")]
    pub block_backend: String,
    /// Optional containerd snapshotter Unix socket to host in-process on the shared NodeImageEngine
    #[arg(long)]
    pub snapshotter_socket: Option<PathBuf>,
    /// Metadata root for the in-process containerd snapshotter
    #[arg(long)]
    pub snapshotter_root: Option<PathBuf>,
    /// Graceful SIGTERM drain window (seconds) before force-unmounting active leases
    #[arg(long, default_value_t = 30)]
    pub drain_timeout_secs: u64,
    /// Maximum idle read-only EROFS mounts retained before LRU eviction (`node` role)
    #[arg(long, default_value_t = 8)]
    pub max_ro_trees: usize,
    /// Maximum local NVMe chunk cache size in GiB before LRU eviction (`node` role, 0 = unlimited)
    #[arg(long, default_value_t = 0)]
    pub max_nvme_gb: u64,
}

impl NodeServeArgs {
    pub fn into_daemon_config(self, layr_home: PathBuf) -> Result<NodeDaemonConfig> {
        Ok(NodeDaemonConfig {
            socket_path: self.socket,
            data_root: self.data_root,
            mount_root: self.mount_root,
            layr_home,
            peer_url: self.peer,
            s3_prefix: self.s3,
            mem_cache_mb: self.mem_cache_mb,
            default_uid: self.uid,
            default_gid: self.gid,
            metrics_listen: self.metrics_listen,
            block_backend: self.block_backend.parse()?,
            snapshotter_socket: self.snapshotter_socket,
            snapshotter_root: self.snapshotter_root,
            drain_timeout_secs: self.drain_timeout_secs,
            max_ro_trees: self.max_ro_trees,
            max_nvme_gb: self.max_nvme_gb,
        })
    }
}

#[derive(Args, Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct ForkOptions {
    /// Workspace name (omit to list)
    pub name: Option<String>,
    /// Base revision, branch, retained work input `run:<id>`, or `crash:<id>`
    #[arg(long)]
    pub from: Option<String>,
    /// Copy dirty state from another line
    #[arg(long)]
    pub from_line: Option<String>,
    /// New or empty directory
    #[arg(long)]
    pub attach: Option<PathBuf>,
    /// Warm caches (comma-separated or `all`)
    #[arg(long, value_delimiter = ',')]
    pub mount: Vec<String>,
    /// Omit private layers
    #[arg(long)]
    pub no_private: bool,
    /// Read-only workspace (EROFS)
    #[arg(long)]
    pub read_only: bool,
    /// Write allowlist globs
    #[arg(long = "allow-write", value_delimiter = ',')]
    pub allow_write: Vec<String>,
    /// Write denylist globs
    #[arg(long = "deny-write", value_delimiter = ',')]
    pub deny_write: Vec<String>,
    /// List workspaces (`layr ls` / `layr lines`)
    #[arg(long, alias = "ls", conflicts_with = "name")]
    pub list: bool,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub remote: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub socket: Option<PathBuf>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub pod_id: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub cache_name: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub target_path: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub workspace: Option<PathBuf>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub s3: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub tree_id: Option<String>,
    #[arg(long = "from-state", hide_short_help = true, help_heading = "Advanced")]
    pub from_state: Option<String>,
    #[arg(long = "extra-lower", hide_short_help = true, help_heading = "Advanced")]
    pub extra_lower: Vec<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub mode: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub skip_git_mtime_sync: bool,
    #[arg(long, default_value_t = 0, hide_short_help = true, help_heading = "Advanced")]
    pub peer_wait_secs: u64,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub mount_crash: bool,
}

impl ForkOptions {
    pub fn validate(&self) -> Result<()> {
        if [&self.name, &self.from, &self.from_line].into_iter().flatten().any(|s| s.trim().is_empty()) {
            bail!("workspace name and source must not be empty");
        }
        let any_some = |xs: &[&Option<String>]| xs.iter().any(|x| x.is_some());
        let has_policy = self.no_private || self.read_only || !self.allow_write.is_empty() || !self.deny_write.is_empty();
        let local = self.from.is_some() || self.attach.is_some() || !self.mount.is_empty() || has_policy;
        let node_only = any_some(&[&self.from_state, &self.tree_id, &self.s3, &self.cache_name, &self.target_path, &self.mode])
            || self.workspace.is_some()
            || !self.extra_lower.is_empty()
            || self.skip_git_mtime_sync
            || self.peer_wait_secs > 0;
        let crash_or_node = self.remote.is_some() || self.socket.is_some() || self.mount_crash;
        let node = node_only || crash_or_node;
        let node_src = any_some(&[&self.from_state, &self.tree_id, &self.s3])
            || self.workspace.is_some()
            || self.mount_crash
            || !self.extra_lower.is_empty();
        if self.list && (local || node || self.from_line.is_some() || self.pod_id.is_some()) {
            bail!("--list cannot be combined with other fork options");
        }
        if self.name.is_none() && self.pod_id.is_none() && !self.restores_crash() && local {
            bail!("fork options require a workspace name: `layr fork <name> ...`");
        }
        if self.pod_id.is_none() && node_only {
            bail!(
                "node cache options (--mode, --tree-id, --cache-name, ...) require --pod-id (drop them for local `layr fork <name>`)"
            );
        }
        if self.pod_id.is_none() && !self.restores_crash() && crash_or_node {
            bail!("--remote, --socket, and --mount-crash require --pod-id or --from crash:<id>");
        }
        if self.pod_id.is_some() && (self.name.is_some() || local) {
            bail!("--pod-id mounts a cluster node cache and cannot be combined with local workspace options");
        }
        if self.from.as_deref().is_some_and(|s| s.starts_with("run:")) && (self.pod_id.is_some() || node_src) {
            bail!("a retained run requires a local workspace");
        }
        if self.from_line.is_some()
            && (self.name.is_none()
                || any_some(&[&self.pod_id, &self.from_state, &self.from])
                || self.attach.is_some()
                || has_policy)
        {
            bail!("--from-line requires a name and cannot be combined with another source, attach or policy");
        }
        Ok(())
    }

    /// `--from crash:<id>` restores a crash snapshot into a folder. The name is that folder, not a line.
    pub fn restores_crash(&self) -> bool {
        self.from.as_deref().is_some_and(|s| s.starts_with("crash:"))
    }

    /// Without a name or another source, `layr fork` lists the workspaces.
    pub fn lists(&self) -> bool {
        self.list || (self.name.is_none() && self.from.is_none() && self.pod_id.is_none())
    }

    pub fn create(mut self, repo: &layr_core::Repo) -> Result<CreatedLine> {
        let name = self.name.take().context("missing workspace name")?;
        if let Some(source) = self.from_line.take() {
            fork_line(repo, name, source, &self.mount)
        } else {
            create_line_with_policy(repo, name, self)
        }
    }
}

#[derive(Args, Debug)]
pub struct CloseArgs {
    pub name: Option<String>,
    /// Force close with dirty files
    #[arg(long)]
    pub force: bool,
    /// Rejection reason recorded for `layr why`
    #[arg(long)]
    pub reason: Option<String>,
    /// Close clean lines whose commits are already ancestors of main (not squash merges)
    #[arg(long, conflicts_with_all = ["name", "pod_id", "expect_tip", "reason", "force"])]
    pub merged: bool,
    /// Close only if the line's `main` head matches this full commit OID
    #[arg(long = "expect-tip")]
    pub expect_tip: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub pod_id: Option<String>,
    #[arg(long, default_value = DEFAULT_NODE_SOCKET, hide_short_help = true, help_heading = "Advanced")]
    pub socket: PathBuf,
}

/// `layr fork` — open an instant CoW workspace (code + layers + warm caches, or `crash:<id>`).
pub fn cmd_fork(ctx: &CliCtx, mut opts: ForkOptions) -> Result<()> {
    opts.validate()?;
    if opts.lists() {
        return cmd_line_list(ctx);
    }
    let socket = opts.socket.take().unwrap_or_else(|| PathBuf::from(DEFAULT_NODE_SOCKET));

    // 1. Restore a frozen crash snapshot: `layr fork [out_dir] --from crash:<state_id>`
    if let Some(ref from_spec) = opts.from
        && let Some(state_id) = from_spec.strip_prefix("crash:")
    {
        let out_dir = opts
            .name
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("./crash-{}", &state_id[..state_id.len().min(10)])));
        return cmd_debug_restore(ctx, state_id.to_string(), out_dir, opts.remote, socket, opts.mount_crash);
    }

    // 2. Cluster node CoW mount: `layr fork --pod-id <pod> ...`
    if let Some(pod_id) = opts.pod_id.take() {
        return cmd_node_mount(ctx, socket, pod_id, opts);
    }

    let repo = ctx.open_repo()?;
    ctx.check_rev_in_active_line(&repo, opts.from.as_deref())?;
    let verb = if opts.from_line.is_some() { "Forked" } else { "Created" };
    opts.create(&repo)?.emit(ctx, &repo, verb)
}

#[derive(Args, Debug)]
pub struct SnapOptions {
    /// Snapshot message (repeat `-m` for multiple paragraphs)
    #[arg(short = 'm', long = "message", action = clap::ArgAction::Append)]
    pub message_flag: Vec<String>,
    /// Target layer (`main`, `private`, ...)
    #[arg(long)]
    pub layer: Option<String>,
    /// Amend previous commit
    #[arg(long)]
    pub amend: bool,
    /// Allow committing across layers
    #[arg(long)]
    pub allow_mixed: bool,
    /// Save 1ms working-copy checkpoint
    #[arg(long)]
    pub checkpoint: bool,
    /// Snapshot artifact/cache without moving HEAD
    #[arg(long)]
    pub artifact: Option<String>,
    #[arg(long, default_value = "tree", hide_short_help = true, help_heading = "Advanced")]
    pub format: String,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub workspace: Option<PathBuf>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub image_path: Option<PathBuf>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub pod_id: Option<String>,
    #[arg(long, default_value = DEFAULT_NODE_SOCKET, hide_short_help = true, help_heading = "Advanced")]
    pub socket: PathBuf,
    #[command(flatten)]
    pub img: ImageSpecArgs,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub notes: Option<String>,
    /// Optional path filters
    pub paths: Vec<String>,
}

/// `layr snap` — commit code (`HEAD`), save a 1ms checkpoint (`--checkpoint`), or snapshot an
/// immutable binary artifact (`--artifact <name|path>`) without moving `HEAD`.
pub fn cmd_snap(ctx: &CliCtx, opts: SnapOptions) -> Result<i32> {
    let message_flag = (!opts.message_flag.is_empty()).then(|| opts.message_flag.join("\n\n"));
    // 1. Binary artifact / cache / image / crash snapshot (NEVER moves HEAD!)
    if let Some(artifact) = opts.artifact {
        let fmt = opts.format.to_ascii_lowercase();
        match fmt.as_str() {
            "crash" => {
                let dir = Some(PathBuf::from(&artifact)).filter(|p| p.exists());
                cmd_debug_freeze(
                    ctx,
                    DebugFreezeArgs {
                        socket: opts.socket,
                        pod_id: opts.pod_id,
                        dir,
                        workspace: opts.workspace,
                        command: None,
                        exit_code: None,
                        notes: opts.notes.or(message_flag),
                        remote: opts.img.remote,
                    },
                )?;
                return Ok(0);
            }
            "ext4" | "block-cow" => {
                let (name, img) = match opts.image_path {
                    Some(p) => (artifact, p),
                    None => {
                        let p = PathBuf::from(&artifact);
                        let n = p.file_stem().and_then(|s| s.to_str()).unwrap_or("ext4").to_string();
                        (n, p)
                    }
                };
                cmd_cache_save_ext4(ctx, name, img, opts.workspace.unwrap_or_else(|| PathBuf::from(".")))?;
                return Ok(0);
            }
            "erofs" | "tree" => {
                let erofs = fmt == "erofs";
                let p = Path::new(&artifact);
                if erofs && (opts.img.push_oci.is_some() || (p.exists() && opts.workspace.is_none())) {
                    cmd_image_compose(ctx, vec![p.to_owned()], opts.img)?;
                    return Ok(0);
                }
                return cmd_cache_save(ctx, Some(artifact), opts.workspace, false, erofs);
            }
            other => bail!("unknown --format '{other}' (expected one of: tree, erofs, ext4, block-cow, crash)"),
        }
    }

    if message_flag.as_deref().is_some_and(|m| m.lines().next().is_none_or(|l| l.trim().is_empty())) {
        bail!("commit message cannot be empty");
    }

    // 2. Lightweight working-copy checkpoint (`--checkpoint`)
    if opts.checkpoint {
        if opts.amend || opts.layer.is_some() || opts.allow_mixed || !opts.paths.is_empty() {
            bail!("--checkpoint cannot be combined with --amend, --layer, --allow-mixed, or path filters");
        }
        cmd_checkpoint_save(ctx, message_flag)?;
        return Ok(0);
    }

    // 3. Standard code snapshot (moves HEAD with layer routing + leak guard).
    // Empty message with `--amend` instructs `Repo::commit` to preserve HEAD's message & trailers.
    let message = match message_flag {
        Some(m) => m,
        None if opts.amend => String::new(),
        None => bail!("pass `-m <message>` to commit, or `--checkpoint` to save a working-copy checkpoint"),
    };
    cmd_commit(ctx, message, opts.layer, opts.amend, opts.allow_mixed, opts.paths)?;
    Ok(0)
}

#[derive(Args, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UnifiedRunOptions {
    #[command(flatten)]
    #[serde(flatten)]
    pub control: jobs::Control,
    #[arg(long, hide = true)]
    #[serde(skip)]
    pub worker: bool,
    /// Freeze current files before queueing a local run. Never certifies HEAD.
    #[arg(long, conflicts_with_all = ["rev", "memo", "bisect", "on_peer", "save_caches"])]
    pub work: bool,
    /// Revision to check (defaults to HEAD).
    pub rev: Option<String>,
    #[arg(long = "rev", hide = true, value_name = "REV", conflicts_with_all = ["rev", "work", "id"])]
    #[serde(skip)]
    pub rev_flag: Option<String>,
    #[arg(long)]
    pub check: Option<String>,
    #[arg(long)]
    pub memo: Option<String>,
    #[arg(long)]
    pub bisect: Option<String>,
    #[arg(long = "on")]
    pub on_peer: Option<String>,
    #[arg(long)]
    pub freeze_on_fail: bool,
    #[arg(long)]
    pub save_caches: bool,
    #[arg(long)]
    pub keep: bool,
    #[arg(long)]
    pub sandbox: bool,
    #[arg(long)]
    pub no_private: bool,
    #[arg(long)]
    pub no_net: bool,
    /// Exclusive FIFO machine lease
    #[arg(long)]
    pub exclusive: bool,
    /// Shared lease slot capacity
    #[arg(long)]
    pub slots: Option<usize>,
    #[arg(long)]
    pub no_lease: bool,
    #[command(flatten)]
    #[serde(flatten)]
    pub memo_options: MemoOptions,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    pub remote: Option<String>,
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    #[serde(skip)]
    pub mount: Vec<String>,
    #[arg(long, default_value = DEFAULT_NODE_SOCKET, hide_short_help = true, help_heading = "Advanced")]
    pub socket: PathBuf,
    #[arg(last = true)]
    pub command: Vec<String>,
}

impl UnifiedRunOptions {
    pub fn validate(&self) -> Result<()> {
        crate::experiment::validate(self)?;
        let ctl = &self.control;
        if [&self.rev, &self.rev_flag, &self.check, &self.memo, &self.on_peer, &ctl.id, &ctl.compare]
            .into_iter()
            .flatten()
            .any(|s| s.trim().is_empty())
        {
            bail!("run selectors must not be empty");
        }
        let has_sandbox = self.sandbox || self.no_private || self.no_net;
        let has_lease = self.exclusive || self.slots.is_some() || self.no_lease;
        let has_rev = self.rev.is_some() || self.rev_flag.is_some();
        let has_exec = has_rev || self.check.is_some() || self.on_peer.is_some() || self.bisect.is_some();
        if ctl.id.is_some() {
            if ctl.bg
                || self.work
                || has_exec
                || !self.command.is_empty()
                || self.memo.is_some()
                || has_sandbox
                || has_lease
                || self.save_caches
                || self.keep
                || self.freeze_on_fail
            {
                bail!("run ID cannot be combined with a new command");
            }
        } else if ctl.wait || ctl.timeout.is_some() || ctl.cancel || ctl.cursor.is_some() || ctl.artifact.is_some() {
            bail!("missing run ID (use wait/timeout/cancel/cursor/artifact only with id; foreground runs wait automatically)");
        }
        ctl.wait_limit()?;
        if ctl.cancel && ctl.timeout.is_some() {
            bail!("--cancel always waits for cleanup; drop --timeout");
        }
        resolve_lease_mode(self.exclusive, self.slots, self.no_lease)?;
        if self.work && (has_rev || self.on_peer.is_some() || self.save_caches || self.bisect.is_some()) {
            bail!("--work requires a local line without a revision, --on, --bisect or --save-caches");
        }
        if ctl.bg && (self.on_peer.is_some() || self.bisect.is_some()) {
            bail!("--bg requires a local run");
        }
        if self.bisect.is_some()
            && (has_rev
                || self.check.is_some()
                || has_sandbox
                || has_lease
                || self.freeze_on_fail
                || self.keep
                || self.save_caches)
        {
            bail!(
                "--bisect cannot be combined with rev, --check, --sandbox, --freeze-on-fail, --keep, --save-caches, or lease flags"
            );
        }
        if !self.mount.is_empty() {
            bail!("layr run auto-mounts declared caches; drop --mount (only layr fork takes --mount)");
        }
        if self.remote.is_some() && self.memo.is_none() && !self.freeze_on_fail {
            bail!("--remote is only used with --memo or --freeze-on-fail (to run on a peer, use --on <peer>)");
        }
        if self.memo.is_some() && (has_sandbox || has_exec || self.work || ctl.bg) {
            bail!("--memo cannot be combined with sandbox, revision, peer, check, work, bg or bisect options");
        }
        Ok(())
    }
}

/// Scan bounded line prefixes, including the first error before the tail.
pub(crate) fn build_run_digest(res: &layr_run::RunResult, job: &layr_run::Job) -> layr_api::RunDigest {
    use std::io::{BufRead, BufReader, Read};
    let mut tail = VecDeque::<String>::new();
    let mut signals: [Vec<(String, usize)>; 2] = Default::default();
    let mut total_lines = 0;
    let mut bytes = vec![];
    let mut input = job.reader().map(BufReader::new);
    while let Ok(reader) = &mut input {
        bytes.clear();
        if !matches!(reader.take(4096).read_until(b'\n', &mut bytes), Ok(n) if n > 0) {
            break;
        }
        if !bytes.ends_with(b"\n") {
            let _ = reader.skip_until(b'\n');
        }
        let line = String::from_utf8_lossy(&bytes);
        total_lines += 1;
        if tail.len() == 40 {
            let prev = tail.pop_front().unwrap();
            let lower = prev.to_ascii_lowercase();
            let group =
                if ["error", "failed", "panicked", "fatal:", "assertion", "traceback"].iter().any(|key| lower.contains(key)) {
                    Some(0)
                } else {
                    lower.starts_with("warning:").then_some(1)
                };
            if let Some(i) = group {
                if let Some((_, n)) = signals[i].iter_mut().find(|(s, _)| *s == prev) {
                    *n += 1;
                } else if signals[i].len() < 4 {
                    signals[i].push((prev, 1));
                }
            }
        }
        tail.push_back(clip_chars(line.trim_end_matches(['\r', '\n']), 400));
    }
    let mut signal_lines: Vec<_> =
        signals.into_iter().flatten().map(|(line, n)| if n == 1 { line } else { format!("{line} (×{n})") }).collect();
    for warning in job.cache_warnings.lock().unwrap().iter() {
        signal_lines.push(clip_chars(&format!("warning: {warning}"), 400));
    }
    layr_api::RunDigest {
        run: res.run.clone(),
        exit_code: res.exit_code,
        duration_ms: res.duration_ms,
        commit_oid: Some(res.commit_oid.clone()),
        skipped: res.skipped_unchanged,
        reused_from_commit: res.reused_from_commit.clone(),
        work_slots_saved: res.work_slots_saved,
        skipped_caches: res.skipped_caches.clone(),
        state_id: None,
        log_ref: None,
        total_lines,
        signal_lines,
        tail: tail.into(),
    }
}

/// Unified `layr run` supporting checks (`check:<name>` or `--check`), `--memo`, `--bisect`,
/// `--on <peer>`, `--sandbox`, and `--freeze-on-fail`.
pub fn cmd_run_unified(ctx: &CliCtx, mut opts: UnifiedRunOptions) -> Result<i32> {
    if opts.worker {
        let mut input: UnifiedRunOptions = serde_json::from_reader(std::io::stdin())?;
        input.validate()?;
        input.worker = true;
        match jobs::dispatch(ctx, input) {
            Ok(v) if v.get("error").is_some() => ctx.emit_json(&v)?,
            Err(e) => ctx.emit_json(&json!({"error": format!("{e:#}")}))?,
            _ => {}
        }
        return Ok(0);
    }
    // Only the positional CLI argument accepts the check:name shorthand.
    if opts.check.is_none()
        && let Some(name) = opts.rev.as_deref().and_then(|r| r.strip_prefix("check:"))
    {
        if name.trim().is_empty() {
            bail!("missing check name");
        }
        opts.check = Some(name.into());
        opts.rev = None;
    }
    if opts.rev.is_none() {
        opts.rev = opts.rev_flag.take();
    }

    opts.validate()?;

    // 1. Bisect mode: `layr run --bisect good..bad -- <cmd...>`
    if let Some(range) = opts.bisect {
        let res = execute_bisect_range(ctx, &range, opts.on_peer, opts.command)?;
        print_bisect(ctx, &res)?;
        return Ok(0);
    }

    // 2. Sound VFS memoization mode: `layr run --memo <name> -- <cmd...>`
    if let Some(memo_name) = opts.memo {
        let lease_mode = resolve_lease_mode(opts.exclusive, opts.slots, opts.no_lease)?;
        let workspace = opts.memo_options.workspace.clone();
        let (command_str, notes) = (opts.command.join(" "), format!("auto-frozen on memo '{memo_name}' failure"));
        let rep = opts.memo_options.execute(ctx, memo_name, opts.command, opts.remote.clone(), lease_mode)?;
        if !ctx.json {
            print_memo_report(&rep);
        }
        let freeze = (rep.exit_code != 0 && opts.freeze_on_fail)
            .then(|| {
                exec_debug_freeze(
                    ctx,
                    DebugFreezeArgs {
                        socket: opts.socket,
                        pod_id: None,
                        dir: Some(workspace.clone()),
                        workspace: Some(workspace),
                        command: Some(command_str),
                        exit_code: Some(rep.exit_code),
                        notes: Some(notes),
                        remote: opts.remote,
                    },
                )
                .ok()
            })
            .flatten();
        if ctx.json {
            let mut v = to_value(&rep)?;
            if let Some(fr) = freeze {
                v["freeze"] = to_value(fr)?;
            }
            ctx.emit_json(&v)?;
        } else if let Some(fr) = freeze {
            print_debug_freeze(&fr);
        }
        return Ok(rep.exit_code);
    }

    let ctl = &opts.control;
    let emit = ctx.json || ctl.bg || ctl.id.is_some() || ctl.experiment();
    let propagate = ctl.wait_limit()?.is_some() || ctl.id.is_none();
    let reply = jobs::dispatch(ctx, opts)?;
    if emit {
        ctx.emit_json(&reply)?;
    }
    if reply["timed_out"] == true {
        return Ok(jobs::TIMEOUT_EXIT);
    }
    let failed = matches!(reply["state"].as_str(), Some("lost" | "cancelled" | "error"));
    Ok(if propagate { reply["exit_code"].as_i64().unwrap_or(i64::from(failed)) as i32 } else { 0 })
}

#[derive(Args, Debug)]
pub struct LandOptions {
    /// Check the merge candidate without advancing either line
    #[arg(long, conflicts_with_all = ["drain", "peers", "max_parallel", "list_queue", "speculative"])]
    preview: bool,
    /// Rev/line to merge (omit to land `@` into `main`)
    rev: Option<String>,
    /// Target line/ref (default: `main`)
    #[arg(long, alias = "into")]
    target: Option<String>,
    /// Auto-snapshot dirty `main` edits before landing
    #[arg(short = 'm', long, action = clap::ArgAction::Append)]
    message: Vec<String>,
    /// Rebase onto target before landing (retries on race)
    #[arg(long)]
    rebase: bool,
    /// Close feature line after clean land
    #[arg(long)]
    close: bool,
    /// CAS guard: expected target OID
    #[arg(long = "expect", alias = "expect-head")]
    expect: Option<String>,
    /// Submit to merge queue
    #[arg(long)]
    queue: bool,
    #[arg(long)]
    title: Option<String>,
    #[arg(long, hide_short_help = true, help_heading = "Advanced")]
    speculative: bool,
    #[arg(long, default_value_t = 4, hide_short_help = true, help_heading = "Advanced")]
    max_parallel: usize,
    #[arg(long = "peers", value_delimiter = ',', hide_short_help = true, help_heading = "Advanced")]
    peers: Vec<String>,
    #[arg(long)]
    drain: bool,
    #[arg(long = "list-queue", alias = "ls")]
    list_queue: bool,
}

impl LandOptions {
    pub fn run(self, ctx: &CliCtx) -> Result<i32> {
        let Self {
            rev,
            target,
            message,
            rebase,
            close,
            preview,
            expect,
            queue,
            title,
            speculative,
            max_parallel,
            peers,
            drain,
            list_queue,
        } = self;
        if list_queue {
            return cmd_change_list(ctx, Some("queued".into())).map(|_| 0);
        }
        let dispatch = speculative || !peers.is_empty();
        if drain || (rev.is_none() && dispatch) {
            return cmd_queue_run(ctx, speculative, max_parallel, peers).map(|_| 0);
        }
        let message = (!message.is_empty()).then(|| message.join("\n\n"));
        let extra = LandExtra { message, rebase, close, preview, allow_conflicts: false };
        if ctx.json && queue && dispatch {
            let LandOutcome::Queued(ch) = execute_land(ctx, rev, true, target, title, expect, extra)? else {
                bail!("expected queued land outcome");
            };
            let outcomes = run_queue_drain(ctx, speculative, max_parallel, peers)?;
            ctx.emit_json(&json!({ "queued": ch, "outcomes": outcomes }))?;
            return Ok(0);
        }
        let code = cmd_merge(ctx, rev, queue, target, title, expect, extra)?;
        if queue && dispatch {
            cmd_queue_run(ctx, speculative, max_parallel, peers)?;
        }
        Ok(code)
    }
}

#[derive(Args, Debug)]
pub struct PushOptions {
    pub remote: Option<String>,
    #[arg(long = "layer", value_delimiter = ',')]
    pub layers: Vec<String>,
    #[arg(long)]
    pub caches: bool,
    #[arg(long)]
    pub tags: bool,
    #[arg(long)]
    pub all: bool,
    #[arg(long = "expect", alias = "expect-head")]
    pub expect: Option<String>,
    /// Git remotes only: push the current line's head to `refs/heads/<BRANCH>` (for a PR)
    #[arg(long)]
    pub branch: Option<String>,
    /// With `--branch`: allow a non-fast-forward update (with lease)
    #[arg(long, requires = "branch")]
    pub force: bool,
    #[arg(long)]
    pub keep_cache_entries: Option<usize>,
    #[arg(long = "from", hide_short_help = true, help_heading = "Advanced")]
    pub from_dirs: Vec<PathBuf>,
    #[command(flatten)]
    pub oci: PushOciArgs,
}

/// `layr push` extended with explicit `oci://` image publishing (`layr push oci://... --from <dir>`).
pub fn cmd_push_unified(ctx: &CliCtx, opts: PushOptions) -> Result<()> {
    let PushOptions { remote, layers, caches, tags, all, expect, branch, force, keep_cache_entries, from_dirs, oci } = opts;
    if let Some(ref target) = remote
        && let Some(oci_ref) = target.strip_prefix("oci://")
    {
        if from_dirs.is_empty() {
            bail!("pass `--from <rootfs_dir_or_tar>` when pushing an OCI image: `layr push {target} --from ./rootfs`");
        }
        let img = ImageSpecArgs { remote: None, s3: None, push_oci: Some(oci_ref.to_string()), oci };
        return cmd_image_compose(ctx, from_dirs, img);
    }
    if let Some(branch) = branch {
        if tags || all || caches || expect.is_some() || !layers.is_empty() {
            bail!("--branch cannot be combined with --tags, --all, --caches, --expect or --layer");
        }
        return cmd_push_branch(ctx, remote, &branch, force);
    }
    cmd_push(ctx, remote, layers, caches, tags, all, expect, keep_cache_entries)
}

#[derive(Args, Debug)]
pub struct DaemonStartOptions {
    /// Internal handoff, bound to the exact daemon being replaced.
    #[arg(long, hide = true)]
    pub replace_pid: Option<u32>,
    /// Daemon role: `local` (VFS + PeerServer + compiler cache), `peer` (PeerServer + GC + compiler cache), or `node` (EKS CoW mounts + optional containerd snapshotter)
    #[arg(long, default_value = "local")]
    pub role: String,
    #[arg(long, default_value = "0.0.0.0:7420")]
    pub listen: String,
    /// Periodically check Layr Cloud for new releases and self-update (`local` role)
    #[arg(long)]
    pub autoupdate: bool,
    #[arg(long, default_value_t = 86400)]
    pub autoupdate_interval_secs: u64,
    #[command(flatten)]
    pub peer_flags: PeerServeFlags,
    #[command(flatten)]
    pub node: NodeServeArgs,
    /// Also serve the `containerd` v2 proxy snapshotter alongside the node daemon (`node` role)
    #[arg(long)]
    pub snapshotter: bool,
}

/// `layr daemon start --role local|peer|node` — one unified daemon entry point.
pub fn cmd_daemon_start(ctx: &CliCtx, opts: DaemonStartOptions) -> Result<()> {
    match opts.role.to_ascii_lowercase().as_str() {
        "local" => cmd_host_start(ctx, opts.listen, opts.autoupdate, opts.autoupdate_interval_secs, opts.replace_pid),
        "peer" => cmd_peer_serve(ctx, PeerServeOptions { listen: opts.listen, pair_caps: None, flags: opts.peer_flags }),
        "node" => {
            let mut n = opts.node;
            if opts.snapshotter && n.snapshotter_socket.is_none() {
                n.snapshotter_socket = Some(PathBuf::from("/run/layr/snapshotter.sock"));
                if n.snapshotter_root.is_none() {
                    n.snapshotter_root = Some(PathBuf::from("/mnt/k8s-disks/0/layr-snapshotter"));
                }
            }
            cmd_node_serve(ctx, n)
        }
        other => bail!("unknown --role '{other}' (expected: local, peer, or node)"),
    }
}

/// `layr daemon status` — check local/peer host daemon and (if present) node CoW socket.
/// Pass `--role node` for strict cluster node-daemon readiness probes.
pub fn cmd_daemon_status(ctx: &CliCtx, role: Option<String>, node_socket: PathBuf) -> Result<()> {
    match role.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("node") => cmd_node_status(ctx, node_socket),
        Some("local" | "peer") => cmd_host_status(ctx),
        Some(other) => bail!("unknown --role '{other}' (expected: local, peer, or node)"),
        None => {
            cmd_host_status(ctx)?;
            if !ctx.json && node_socket.exists() {
                let _ = cmd_node_status(ctx, node_socket);
            }
            Ok(())
        }
    }
}

/// `layr sys version` — print canonical version string.
pub fn print_version(ctx: &CliCtx) -> Result<()> {
    let build_id = option_env!("LAYR_BUILD_ID").unwrap_or("dev");
    let (version, os, arch) = (env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    ctx.emit_or(&json!({ "version": version, "build_id": build_id, "os": os, "arch": arch }), || {
        println!(
            "layr version {version} ({build_id} {os}-{arch})\nChanges: {}",
            crate::cmd_release::changes_url(version, version)
        );
    })
}
