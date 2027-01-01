#![cfg_attr(test, allow(clippy::disallowed_methods))]
// A downstream reader (e.g. head) may close stdout while a command still has
// cleanup to do. Stop writing, finish the command, then report real I/O errors.
// Protocol streams (MCP, host sockets) keep their own error handling.
static OUTPUT_ERROR: OnceLock<io::Error> = OnceLock::new();
static JSON_MODE: AtomicBool = AtomicBool::new(false);

fn output_raw(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) {
    if OUTPUT_ERROR.get().is_none()
        && let Err(err) = write(&mut io::stdout().lock())
    {
        let _ = OUTPUT_ERROR.set(err);
    }
}

fn output(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) {
    if JSON_MODE.load(Ordering::Relaxed) {
        let _ = OUTPUT_ERROR.set(io::Error::other("non-JSON output attempted with --json"));
        return;
    }
    output_raw(write);
}

pub(crate) fn output_json(line: &str) {
    output_raw(|out| writeln!(out, "{line}"));
}

macro_rules! println {
    ($($arg:tt)*) => { crate::output(|out| { use std::io::Write as _; writeln!(out, $($arg)*) }) };
}
macro_rules! print {
    ($($arg:tt)*) => { crate::output(|out| { use std::io::Write as _; write!(out, $($arg)*) }) };
}

mod cc_daemon;
mod cmd_cache_seed;
mod cmd_cache_vol;
mod cmd_collab;
mod cmd_net;
mod cmd_node;
mod cmd_release;
mod cmd_surface;
mod cmd_vcs;
mod context;
mod experiment;
mod host_vfs;
mod jobs;
mod mcp;
mod sync_loop;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use cmd_surface::*;
use context::CliCtx;
use layr_core::{AmendRefused, Repo, git::set_layr_exe, layr_home, layr_home_env, shell_quote_arg};
use layr_node::client::DEFAULT_NODE_SOCKET;
use layr_objects::cost::{self, Cost};
use layr_run::LeaseMode;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Parser, Debug)]
#[command(name = "layr", version, about = "Layr — CoW workspaces, stacked layers, caches, and agentic VCS")]
struct Cli {
    /// Layr home dir ($LAYR_HOME)
    #[arg(long, global = true, hide_short_help = true)]
    home: Option<PathBuf>,

    /// Project name (auto-detected)
    #[arg(long, short = 'p', global = true)]
    project: Option<String>,

    /// Workspace/line name (auto-detected)
    #[arg(long, short = 'l', global = true)]
    line: Option<String>,

    /// Run as if started in `<dir>` (Git-style `-C`)
    #[arg(short = 'C', long = "cwd", global = true, hide = true)]
    cwd: Option<PathBuf>,

    /// JSON output
    #[arg(long, global = true)]
    json: bool,

    /// Write deterministic cost counters JSON snapshot to `<path>` on exit
    #[arg(long = "cost-out", global = true, hide = true)]
    cost_out: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    // =========================================================================
    // 1. State & Workspaces (primary v2.3 surface)
    // =========================================================================
    /// Create project or open remote (`peer://`, Git, `s3://`)
    #[command(alias = "init")]
    New {
        /// Project name or remote URL (`peer://`, Git, `s3://`)
        src: Option<String>,
        /// Local project name when opening a remote URL
        name: Option<String>,
        /// Import local Git repo
        #[arg(long)]
        from_git: Option<PathBuf>,
        /// Eagerly download all blobs
        #[arg(long)]
        full: bool,
        #[arg(long, default_value = "origin")]
        remote_name: String,
        #[arg(long, default_value_t = 10)]
        priority: u32,
    },
    /// Create a workspace (list with `layr ls`)
    #[command(
        after_help = "Use the run.id from a local work check to try an edit on the same input.\n  layr fork trial --from run:<id>"
    )]
    Fork(ForkOptions),
    /// Remove a workspace (pass `--reason` to record rejected approach for `why`)
    #[command(aliases = ["rm", "delete", "drop", "remove"])]
    Close(cmd_surface::CloseArgs),
    /// Commit code (`-m`), save 1ms checkpoint (`--checkpoint`), or snapshot `--artifact`
    #[command(visible_alias = "commit")]
    Snap(SnapOptions),
    /// Workspace status & overlaps (pass `<paths...>` for sibling radar + path notes)
    Status {
        /// Include stale (>7d) overlaps
        #[arg(long)]
        all_overlaps: bool,
        /// Repo paths for sibling radar & notes
        paths: Vec<String>,
    },
    /// Unified diff (auto-summarizes large diffs; pass `--full` or paths)
    Diff(cmd_vcs::DiffArgs),
    /// Commit history (revsets + `--author`/`--since`/`--until`/`--grep`/`--path`)
    Log {
        revset: Option<String>,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        #[command(flatten)]
        filter: cmd_vcs::LogFilter,
        /// File or folder prefix
        #[arg(long = "path", alias = "dir")]
        path: Option<String>,
        /// Accepted for Git muscle memory (compact one-line format is already the default)
        #[arg(long, hide = true)]
        oneline: bool,
    },
    /// Undo last op (`--log`, `--checkpoint <N>`, `--reason`, `--op <id>`)
    Undo {
        /// Show op-log
        #[arg(long)]
        log: bool,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Roll back to checkpoint epoch
        #[arg(long)]
        checkpoint: Option<u32>,
        /// List checkpoints
        #[arg(long)]
        checkpoints: bool,
        /// Rejection reason recorded for `layr why`
        #[arg(long)]
        reason: Option<String>,
        /// CAS guard: require latest op_id to match
        #[arg(long = "op")]
        expected_op_id: Option<String>,
    },

    // =========================================================================
    // 2. Compute
    // =========================================================================
    /// Run checks or commands (`--check`, `--memo`, `--sandbox`, `--exclusive`)
    #[command(override_help = r#"Usage: layr run [REV | --work] [--check NAME | -- COMMAND...]
       layr run --id ID [--wait | --timeout S | --cancel] [--cursor BYTE | --artifact PATH]

Compare working files (defaults to HEAD)
  --compare REV    Show new and existing diagnostics
  --minimize SUBSTR Isolate edits reproducing a failure substring (64 runs max)

Jobs
  --bg             Return a pinned run ID
  --id ID --timeout S  Block until done; exit 124 on timeout
  --id ID --compare ID   Compare two recorded runs
  --bisect GOOD..BAD     Locate a failing revision

Execution
  --sandbox  --no-net  --no-private  --keep  --save-caches  --freeze-on-fail
  --exclusive  --slots N  --no-lease  --on PEER  --remote URL  --socket PATH
  --memo KEY  --workspace DIR  --env-key KEY  --exclude PATH  --input PATH  --cache-failures  --no-cache

Global
  -p, --project NAME  -l, --line NAME  --home DIR  --json  -h, --help"#)]
    Run(UnifiedRunOptions),

    // =========================================================================
    // 3. Stacked Layers (first-class concept)
    // =========================================================================
    /// Manage stacked public, Git, private E2EE, and asset layers
    Layer {
        #[command(subcommand)]
        sub: LayerCmd,
    },

    // =========================================================================
    // 4. Delivery, Review & Releases
    // =========================================================================
    /// Reviewable changes, approvals, notes, and attachments
    #[command(args_conflicts_with_subcommands = true)]
    Review {
        #[command(subcommand)]
        sub: Option<ReviewCmd>,
        #[arg(hide = true)]
        change_id: Option<String>,
        #[arg(long, default_value = "approve", hide = true)]
        verdict: String,
        #[arg(long, default_value = "", hide = true)]
        body: String,
    },
    /// Land line into `main` or merge `<rev>` (`-m`, `--rebase`, `--close`, `--expect`)
    Land(LandOptions),
    /// Attach signed release artifacts or publish to Layr Cloud
    Release {
        tag: String,
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        public_url: Option<String>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        append: bool,
        #[arg(long)]
        no_local: bool,
        files: Vec<PathBuf>,
    },

    // =========================================================================
    // 5. Network (strict directional boundary: pull in / push out)
    // =========================================================================
    /// Pull from remote (`peer://`, `s3://`, Git)
    Pull {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
        #[arg(long)]
        fetch_only: bool,
    },
    /// Push to remote (Git zero-leak, `peer://`, `s3://`; or `oci://... --from <dir>`)
    Push(PushOptions),

    // =========================================================================
    // 6. Trust, Unified Daemon, Maintenance & Git Plumbing
    // =========================================================================
    /// Identity, pairing, gates, and remotes (`id`, `pair`, `gate`, `remote`)
    Trust {
        #[command(subcommand)]
        sub: TrustCmd,
    },
    /// Background daemon (`start --role local|peer|node`, `restart`, `stop`, `status`)
    #[command(alias = "host")]
    Daemon {
        #[command(subcommand)]
        sub: DaemonCmd,
    },
    /// Maintenance (`gc`, `sweep`, `stats`, `doctor`, `config`, `update`, `version`)
    Sys {
        #[command(subcommand)]
        sub: SysCmd,
    },
    /// Git bridge (`show`, `blame`, `rebase`, `stash`, `cherry-pick`, `revert`, `ref`, `tag`)
    Git {
        #[command(subcommand)]
        sub: GitBridgeCmd,
    },
    /// Mount, publish, and inspect cache volumes
    Cache {
        #[command(subcommand)]
        sub: CacheCmd,
    },
    /// Model Context Protocol stdio server (`layr mcp serve`)
    Mcp {
        #[command(subcommand)]
        sub: McpCmd,
    },
    /// Explain provenance, notes, reviews, and checks for a file/line range
    Why {
        path: String,
        #[arg(long, default_value = "@")]
        rev: String,
        /// 1-based line range (`A,B`, `A-B`, or `A`)
        #[arg(short = 'L', long = "lines")]
        lines: Option<String>,
        #[arg(long)]
        layer: Option<String>,
    },

    // =========================================================================
    // Remaining Legacy v2 Subcommands (non-1:1 arg shapes; 1:1 aliases live in normalize_legacy_argv)
    // =========================================================================
    #[command(hide = true)]
    Merge {
        rev: String,
        #[arg(long)]
        queue: bool,
        #[arg(long, default_value = "refs/heads/main")]
        target: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
    #[command(hide = true)]
    Line {
        #[command(subcommand)]
        sub: LineCmd,
    },
    #[command(hide = true)]
    Checkpoint {
        #[command(subcommand)]
        sub: CheckpointCmd,
    },
    #[command(hide = true)]
    Bisect {
        good: String,
        bad: String,
        #[arg(long = "on")]
        on_peer: Option<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    #[command(hide = true)]
    Queue {
        #[command(subcommand)]
        sub: QueueCmd,
    },
    #[command(hide = true)]
    Peer {
        #[command(subcommand)]
        sub: PeerCmd,
    },
    #[command(hide = true)]
    Node {
        #[command(subcommand)]
        sub: NodeCmd,
    },
    #[command(hide = true)]
    Image {
        #[command(subcommand)]
        sub: ImageCmd,
    },
    #[command(hide = true)]
    Snapshotter {
        #[command(subcommand)]
        sub: SnapshotterCmd,
    },
    #[command(hide = true)]
    Memo {
        #[command(subcommand)]
        sub: MemoCmd,
    },
    #[command(hide = true)]
    Debug {
        #[command(subcommand)]
        sub: DebugCmd,
    },
    #[command(hide = true)]
    Clone {
        source: String,
        project: String,
        #[arg(long)]
        lazy: bool,
        #[arg(long, default_value = "origin")]
        remote_name: String,
        #[arg(long, default_value_t = 10)]
        priority: u32,
    },
}

// =============================================================================
// Primary v2.3 Subcommand Trees
// =============================================================================

#[derive(Args, Debug)]
struct CommentArgs {
    target_id: String,
    #[arg(long)]
    body: String,
}

#[derive(Args, Debug)]
struct AttachArgs {
    target_id: String,
    #[arg(long)]
    file: PathBuf,
    #[arg(long, default_value = "")]
    caption: String,
}

#[derive(Args, Debug, Clone)]
struct SweepArgs {
    /// Deprecated positional cache name (no-op; run state is swept project-wide)
    name: Option<String>,
    /// List what would be removed or scanned; change nothing
    #[arg(long)]
    dry_run: bool,
    /// Keep run state younger than this many seconds
    #[arg(long, default_value_t = 3600)]
    grace_secs: u64,
    /// Internal: drain `.layr-trash` across projects
    #[arg(long, hide = true, conflicts_with_all = ["name", "dry_run", "grace_secs"])]
    trash_only: bool,
}

#[derive(Args, Debug)]
struct ConflictStopArgs {
    /// Stop on new conflicts and leave the workspace unchanged (default: `[rebase] stop_on_conflicts`)
    #[arg(long)]
    stop_on_conflicts: bool,
    /// Write/commit new conflicts with markers, also when `[rebase] stop_on_conflicts` is set
    #[arg(long, conflicts_with = "stop_on_conflicts")]
    no_stop_on_conflicts: bool,
}

impl ConflictStopArgs {
    fn choice(&self) -> Option<bool> {
        self.stop_on_conflicts.then_some(true).or(self.no_stop_on_conflicts.then_some(false))
    }
}

macro_rules! subcmd {
    ($($(#[$meta:meta])* enum $name:ident { $($body:tt)* })*) => {
        $(#[derive(Subcommand, Debug)] $(#[$meta])* enum $name { $($body)* })*
    };
}

subcmd! {
enum ReviewCmd {
    /// Open a reviewable change for the current workspace or revision
    Open {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long, default_value = "refs/heads/main")]
        target: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
    /// List reviewable changes
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        status: Option<String>,
    },
    /// Show change details, reviews, comments, and attachments
    Show { id: String },
    /// Close a change
    Close { id: String },
    /// Sign an Ed25519 approval verdict on a change
    Approve {
        change_id: String,
        #[arg(long, default_value = "")]
        body: String,
    },
    /// Sign an Ed25519 request-changes verdict on a change
    RequestChanges {
        change_id: String,
        #[arg(long, default_value = "")]
        body: String,
    },
    /// Attach a signed comment to a change
    Comment(CommentArgs),
    /// Attach a signed file/screenshot blob to a change or commit
    Attach(AttachArgs),
}

enum McpCmd {
    /// Serve Layr tools over newline-delimited JSON-RPC 2.0 on stdin/stdout
    Serve,
}

enum TrustCmd {
    /// Show this machine's Ed25519/X25519 peer identity
    Id,
    /// Create a role-scoped one-time invite (`--role contributor|reader|admin`) without sharing `layer:*` by default
    Invite {
        /// Preset capability role: `reader` (`read`), `contributor` (`read,write`), or `admin` (`read,write,run`)
        #[arg(long, default_value = "contributor")]
        role: String,
        #[command(flatten)]
        pair: cmd_net::PairArgs,
    },
    /// Start a one-time LAN pairing session (`peer serve --pair`)
    Pair(cmd_net::PairArgs),
    /// Join a remote peer using its one-time pairing code
    Join {
        addr: String,
        code: String,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
    },
    /// List paired peers and their capabilities
    #[command(alias = "ls")]
    Peers,
    /// Grant explicit capabilities (`read`, `write`, `run`, `layer:<name>`) to a peer
    Grant {
        peer_id: String,
        #[arg(value_delimiter = ',')]
        caps: Vec<String>,
    },
    /// Revoke peer capabilities (or entire peer with `--all`) and optionally rotate E2EE private layer keys
    Revoke {
        peer_id: String,
        /// Specific capabilities to remove (comma-separated); omit or pass `--all` to remove peer completely
        #[arg(long = "cap", value_delimiter = ',')]
        caps: Vec<String>,
        /// Remove the peer entry completely
        #[arg(long)]
        all: bool,
        /// Rotate E2EE private layer key(s) after revocation so future commits cannot be decrypted by the revoked peer
        #[arg(long = "rotate-layer", value_delimiter = ',')]
        rotate_layers: Vec<String>,
    },
    /// Inspect or configure branch protection gates
    Gate {
        ref_name: Option<String>,
        #[arg(long = "require", value_delimiter = ',')]
        checks: Vec<String>,
        #[arg(long)]
        require_review: bool,
        #[arg(long)]
        clear: bool,
    },
    /// Manage remotes and their layer/cache sync policies
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
}

enum DaemonCmd {
    /// Start the unified Layr daemon (`--role local | peer | node`)
    Start(Box<DaemonStartOptions>),
    /// Start the current binary and keep existing mounts on their original host until closed
    Restart,
    /// Stop the running local daemon
    Stop,
    /// Show daemon health, active mounts, and node NVMe pool stats
    Status {
        /// Optional daemon role filter (`local` or `node`); omit to check both
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
    },
}

enum SysCmd {
    /// Cross-project GC and cache LRU eviction
    Gc {
        #[arg(long)]
        stats: bool,
        #[arg(long, default_value_t = 3600)]
        grace_secs: u64,
        #[arg(long)]
        max_cache_gb: Option<u64>,
    },
    /// Sweep finished runs, record missing line activity and archive idle lines if configured
    Sweep(SweepArgs),
    /// Archive lines: commands that walk lines skip them; every file and commit is kept
    Archive {
        /// Lines to archive now
        names: Vec<String>,
        /// Without names: list lines with no activity for N days (default `lines.archive_after_days`)
        #[arg(long, conflicts_with = "names")]
        inactive_days: Option<u32>,
        /// Without names: archive the listed lines instead of only showing them
        #[arg(long, conflicts_with = "names")]
        apply: bool,
        /// List archived lines
        #[arg(long, conflicts_with_all = ["names", "inactive_days", "apply"])]
        list: bool,
    },
    /// Restore archived lines exactly as they were archived
    Restore {
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Show build-cache and action-cache stats
    Stats {
        #[arg(long)]
        reset: bool,
    },
    /// Diagnose storage, identity, Git interop, and VFS
    Doctor,
    /// Inspect or update `layr.toml` checks/settings and commit author (`user.name`, `user.email`)
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    /// Self-update `layr` with SHA-256 verification
    Update(cmd_release::SelfUpdateArgs),
    /// Print layr version
    Version,
    /// Watch live file overlaps across workspaces
    Watch {
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
    },
}

enum GitBridgeCmd {
    /// Git `core.fsmonitor` v2 hook
    Fsmonitor { version: u32, token: String },
    /// Resolve a revset to its canonical Git commit OID
    RevParse {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(long)]
        short: bool,
    },
    /// Show commit details, files, or exact file bytes (`<rev>:<path>`)
    Show {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long)]
        layer: Option<String>,
    },
    /// Line-by-line commit attribution
    Blame {
        path: String,
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        layer: Option<String>,
    },
    /// Manage Git refs (`heads/*`, `tags/*`, `stash/*`)
    Ref {
        #[command(subcommand)]
        sub: RefCmd,
    },
    /// Create or list immutable Git tags
    Tag { name: Option<String>, rev: Option<String> },
    /// Stash working changes into `refs/stash/*`
    Stash {
        #[command(subcommand)]
        sub: StashCmd,
    },
    /// Rebase the current workspace onto another revision
    Rebase {
        onto: String,
        #[command(flatten)]
        stop: ConflictStopArgs,
    },
    /// Apply a single commit onto the current workspace
    CherryPick {
        rev: String,
        #[command(flatten)]
        stop: ConflictStopArgs,
    },
    /// Create a reverse commit undoing a revision
    Revert {
        rev: String,
        #[command(flatten)]
        stop: ConflictStopArgs,
    },
}

// =============================================================================
// Shared & Legacy Subcommand Enums
// =============================================================================

enum StashCmd {
    Push {
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    Pop {
        stash_ref: Option<String>,
        #[command(flatten)]
        stop: ConflictStopArgs,
    },
    List,
}

enum LineCmd {
    Fork {
        dst: String,
        #[arg(long)]
        from_line: Option<String>,
    },
}

enum CheckpointCmd {
    Rollback { epoch: Option<u32> },
}

enum RefCmd {
    Set {
        name: String,
        rev: String,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(long)]
        immutable: bool,
    },
    List {
        #[arg(long)]
        layer: Option<String>,
        #[arg(long)]
        prefix: Option<String>,
    },
    Delete {
        name: String,
        #[arg(long, default_value = "main")]
        layer: String,
    },
    /// List native-only Git refs across the project or one line
    Native {
        /// Optional line name (defaults to all lines unless --line is passed)
        line_name: Option<String>,
    },
    /// Import native-only Git refs (objects, commit history, and annotated tags) from a line into Layr
    Import {
        /// Specific ref names to import (default: all native-only refs of the line)
        refs: Vec<String>,
        /// Mark imported refs as immutable
        #[arg(long)]
        immutable: bool,
        /// Preview what would be imported without writing to Layr
        #[arg(long)]
        dry_run: bool,
    },
}

enum LayerCmd {
    /// List configured layers and their visibility/remotes
    #[command(alias = "ls")]
    List,
    /// Create a stacked Git-backed (`--visibility git`), E2EE private (`--visibility private`), or E2EE asset (`--visibility asset`) layer
    Create(cmd_vcs::LayerCreateArgs),
    /// Grant a peer access to a layer (`layer:<name>`)
    Grant { layer: String, peer_id: String },
    /// Rotate and sign the active E2EE key for a private/asset layer for all authorized peers
    Rotate { layer: String },
}

enum CacheCmd {
    /// Mount a remote EROFS/ext4 cache volume via `layr-node-daemon`
    Mount(cmd_cache_vol::CacheMountArgs),
    /// Publish a directory or ext4 image as a cache volume (and push to peer)
    Publish(cmd_cache_vol::CachePublishArgs),
    /// Unmount an active cache volume lease
    Unmount {
        #[arg(long)]
        pod_id: String,
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
    },
    /// Show local, node-lease, and optional remote peer cache status
    #[command(visible_alias = "list", alias = "ls")]
    Status {
        #[arg(long, alias = "remote")]
        peer: Option<String>,
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
    },
    /// Save declared caches for HEAD. Run it after the build finished and no process holds a
    /// writable shared mapping of a file in the cache: a write through one keeps the file's times.
    Save {
        name: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        erofs: bool,
        #[arg(long)]
        erofs_only: bool,
    },
    SaveExt4 {
        name: String,
        image_path: PathBuf,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    Warm {
        name: Option<String>,
    },
    FetchWarm(cmd_collab::FetchWarmArgs),
    Stats {
        #[arg(long)]
        reset: bool,
    },
    /// Remove state left by finished runs
    Sweep(SweepArgs),
    Clean,
    /// Garbage-collect unreachable caches (reachability/ownership mode by default; pass `--max-gb` for legacy LRU cap)
    Gc {
        /// Optional size cap in GiB (enables legacy LRU eviction instead of reachability GC)
        #[arg(long)]
        max_gb: Option<u64>,
        /// Explicitly select reachability/ownership GC (default when `--max-gb` is omitted)
        #[arg(long, conflicts_with = "max_gb")]
        reachable: bool,
        /// Show what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    Cc {
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Seed `layr-cc` action cache from a warm Ninja/GN out-dir or compile_commands.json
    SeedCc(cmd_cache_seed::CacheSeedCcArgs),
}

enum QueueCmd {
    Add {
        change_id: String,
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
}

enum NodeCmd {
    Freeze {
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        push: bool,
    },
}

enum ImageCmd {
    Compose {
        #[arg(long = "layer", required = true)]
        layers: Vec<PathBuf>,
        #[command(flatten)]
        img: ImageSpecArgs,
    },
}

enum SnapshotterCmd {
    Serve {
        #[arg(long, default_value = "/run/layr/snapshotter.sock")]
        socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr-snapshotter")]
        root: PathBuf,
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        node_socket: PathBuf,
        #[arg(long)]
        peer: Option<String>,
    },
}

enum MemoCmd {
    Run {
        #[arg(long)]
        name: String,
        #[command(flatten)]
        options: cmd_node::MemoOptions,
        #[arg(long)]
        remote: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

enum DebugCmd {
    Freeze(cmd_node::DebugFreezeArgs),
    Restore {
        state_id: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long, default_value = DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        mount: bool,
    },
}

enum PeerCmd {
    /// Inspect remote peer pool, policy, and per-project cache usage
    Status {
        #[arg(long, alias = "remote")]
        peer: String,
    },
    /// Trigger an immediate policy GC cycle on a remote peer
    Gc {
        #[arg(long, alias = "remote")]
        peer: String,
    },
    /// Prune cache entries for a project on a remote peer
    Prune {
        project: String,
        #[arg(long, alias = "remote")]
        peer: String,
        #[arg(long)]
        cache: Option<String>,
        #[arg(long)]
        gc: bool,
        /// Delete the entire project directory on the peer (use for retired projects)
        #[arg(long)]
        delete_project: bool,
    },
}

enum RemoteCmd {
    Add(cmd_net::RemoteAddArgs),
    #[command(alias = "ls")]
    List,
    #[command(alias = "rm")]
    Remove {
        name: String,
        #[arg(long)]
        local: bool,
    },
}

enum ConfigCmd {
    /// Get a check command or setting by key (e.g. `check.fast`)
    Get { key: String },
    /// Set a check command or setting by key (e.g. `check.fast "tools/check-fast"`)
    Set { key: String, value: String },
    /// List project configuration (`layr.toml`)
    #[command(alias = "ls")]
    List,
}
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(code.clamp(0, 255) as u8)
}

/// Run `argv` unchanged and pass its exit code on; `launch_failure` when it cannot start.
fn passthrough<A: AsRef<std::ffi::OsStr>>(argv: &[A], launch_failure: u8) -> ExitCode {
    let Some((program, args)) = argv.split_first() else { return ExitCode::from(launch_failure) };
    ExitCode::from(
        layr_objects::fsutil::user_exec_cmd(program)
            .args(args)
            .status()
            .map_or(launch_failure, |s| s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)),
    )
}

fn maybe_dispatch_layr_cc() -> Option<ExitCode> {
    let mut args = env::args_os();
    let argv0 = args.next()?;
    let bin_name = Path::new(&argv0).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let stem = bin_name.to_ascii_lowercase();
    if !matches!(stem.strip_suffix(".exe").unwrap_or(&stem), "layr-cc" | "layr2-cc") {
        return None;
    }
    let raw_args: Vec<std::ffi::OsString> = args.collect();
    let Some(compiler_args) = raw_args.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<String>>>() else {
        // Non-UTF-8 arguments cannot go through the text cache protocol; run unchanged without lossy mangling.
        return Some(passthrough(&raw_args, 1));
    };
    // The first argument is the compiler, so these never hide a compile.
    match compiler_args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("{bin_name} {}", env!("CARGO_PKG_VERSION"));
            return Some(ExitCode::SUCCESS);
        }
        Some("--help" | "-h") | None => {
            println!(
                "Usage: {bin_name} <compiler> [args...]\n\n\
Runs the C, C++ or Objective-C compiler through the Layr compile cache of the current project.\n\
Uncacheable commands run unchanged and count as passthroughs.\n  \
LAYR_CC_EXPLAIN=1   print 'layr-cc: passthrough: <reason>' on stderr for each one\n  \
layr sys stats      shows the top passthrough reasons of the project"
            );
            return Some(if compiler_args.is_empty() { ExitCode::from(2) } else { ExitCode::SUCCESS });
        }
        _ => {}
    }

    // Fast path: resolve `(home, project)` without opening SQLite when both home and `LAYR_PROJECT` are explicit,
    // and try the local compiler socket before opening the cache in this process.
    let (home, project_opt) = if layr_home_env().is_some()
        && let Some(p) = env::var("LAYR_PROJECT").ok().filter(|s| !s.trim().is_empty())
    {
        (layr_home(), Some(p))
    } else {
        match CliCtx::resolve(None, None, None, false) {
            Ok(c) => {
                let p = c.require_project().ok();
                (c.home, p)
            }
            // Never break builds if project discovery hits an unreadable/corrupt DB: pass through cleanly.
            Err(_) => (layr_home(), None),
        }
    };

    if let Some(project) = &project_opt
        && let Some(code) = cc_daemon::try_exec_via_cc_daemon(&home, project, &compiler_args)
    {
        return Some(exit_code(code));
    }

    let Some(repo) = project_opt.and_then(|p| CliCtx::open_repo_with_cascade(&home, &p).ok()) else {
        // Outside a Layr project, run the underlying compiler transparently so builds never break!
        return Some(passthrough(&compiler_args, 1));
    };
    Some(exit_code(cmd_collab::exec_compiler(&repo, &compiler_args)))
}

/// The index of the first argument from `i` on that is not a global flag or its value.
fn skip_global_flags(argv: &[String], mut i: usize) -> Option<usize> {
    while i < argv.len() {
        let a = argv[i].as_str();
        if a == "--" {
            return None;
        }
        if matches!(a, "--home" | "--project" | "-p" | "--line" | "-l" | "-C" | "--cwd" | "--cost-out") {
            i += 2;
            continue;
        }
        if a == "--json"
            || ["--home=", "--project=", "--line=", "--cwd=", "--cost-out="].iter().any(|p| a.starts_with(p))
            || (a.len() > 2 && ["-p", "-l", "-C"].iter().any(|p| a.starts_with(p)))
        {
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            return None;
        }
        return Some(i);
    }
    None
}

/// `layr git commit ...` is not a command. Name the real one instead of a bare usage error.
fn refuse_git_commit(argv: &[String]) {
    let Some(i) = skip_global_flags(argv, 1) else { return };
    if argv[i] != "git" {
        return;
    }
    let Some(j) = skip_global_flags(argv, i + 1) else { return };
    if argv[j] == "commit" {
        Cli::command()
            .error(
                clap::error::ErrorKind::InvalidSubcommand,
                "`layr git commit` is not a command; use `layr snap -m <message>` (or `layr snap --amend -m <message>`)",
            )
            .exit();
    }
}

fn next_subcmd(argv: &[String], from: usize, help: &mut bool) -> Option<usize> {
    let i = skip_global_flags(argv, from)?;
    if argv[i] != "help" {
        return Some(i);
    }
    *help = true;
    skip_global_flags(argv, i + 1)
}

/// Rewrite 1:1 legacy aliases into their canonical v2.3 subcommand paths before clap parses.
/// Keeps 100% backwards compatibility without duplicating subcommand trees in `enum Cmd`.
/// `help <alias>` names the same path, without the flags that an alias implies.
fn normalize_legacy_argv(mut argv: Vec<String>) -> Vec<String> {
    let mut help = false;
    let Some(i) = next_subcmd(&argv, 1, &mut help) else { return argv };
    let sub = argv[i].as_str();
    // Normalize Git-style `layr log -5` -> `layr log -n 5`.
    if sub == "log" {
        for j in (i + 1..argv.len()).rev() {
            if let Some(digits) = argv[j].strip_prefix('-')
                && !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                let limit = digits.to_owned();
                argv.splice(j..=j, ["-n".into(), limit]);
            }
        }
        return argv;
    }
    fn expand(path: &[&str], h: bool) -> Vec<String> {
        path.iter().filter(|s| !(h && s.starts_with('-'))).map(ToString::to_string).collect()
    }
    let single: &[&str] = match sub {
        "show" | "blame" | "rebase" | "stash" | "cherry-pick" | "revert" | "ref" | "tag" | "fsmonitor" | "rev-parse" => {
            &["git", sub]
        }
        "protect" => &["trust", "gate"],
        "remote" => &["trust", "remote"],
        "update" | "self-update" | "upgrade" => &["sys", "update"],
        "watch" | "version" | "doctor" | "gc" | "config" => &["sys", sub],
        "fetch" => &["pull", "--fetch-only"],
        "ls" | "list" | "lines" => &["fork", "--list"],
        "comment" => &["review", "comment"],
        "screenshot" => &["review", "attach"],
        _ => &[],
    };
    if !single.is_empty() {
        argv.splice(i..=i, expand(single, help));
        return argv;
    }
    if matches!(sub, "op" | "change" | "peer" | "host" | "node" | "line" | "checkpoint" | "queue") {
        let next_j = next_subcmd(&argv, i + 1, &mut help);
        let help_req = help || argv[i + 1..].iter().any(|a| a == "-h" || a == "--help");
        let Some(j) = next_j else {
            return argv;
        };
        let has_flag = |flag: &str| argv[j + 1..].iter().any(|a| a == flag || a.starts_with(&format!("{flag}=")));
        let has_line_new_name = || {
            let mut k = j + 1;
            while k < argv.len() {
                let a = argv[k].as_str();
                if a == "--" {
                    return k + 1 < argv.len();
                }
                if matches!(
                    a,
                    "--from"
                        | "--attach"
                        | "--allow-write"
                        | "--deny-write"
                        | "--home"
                        | "-p"
                        | "--project"
                        | "-l"
                        | "--line"
                        | "-C"
                ) {
                    k += 2;
                    continue;
                }
                if !a.starts_with('-') {
                    return true;
                }
                k += 1;
            }
            false
        };
        let pair: &[&str] = match (sub, argv[j].as_str()) {
            ("op", "log") => &["undo", "--log"],
            ("change", c @ ("open" | "show" | "close")) => &["review", c],
            ("change", "list" | "ls") => &["review", "ls"],
            ("host", "status") => &["daemon", "status", "--role=local"],
            ("peer", "serve") => &["daemon", "start", "--role=peer"],
            ("peer", c @ ("id" | "join" | "grant")) => &["trust", c],
            ("peer", "list") => &["trust", "peers"],
            ("node", "serve") => &["daemon", "start", "--role=node"],
            ("node", "status") => &["daemon", "status", "--role=node"],
            ("node", "mount") if help_req || has_flag("--pod-id") => &["fork"],
            ("node", "unmount") if help_req || has_flag("--pod-id") => &["close"],
            ("line", "delete") => &["close"],
            ("line", "new") if help_req || has_line_new_name() => &["fork"],
            ("line", "list") => &["fork", "--list"],
            ("checkpoint", "save") => &["snap", "--checkpoint"],
            ("checkpoint", "list") => &["undo", "--checkpoints"],
            ("queue", "list") => &["land", "--list-queue"],
            ("queue", "run") => &["land", "--drain"],
            _ => &[],
        };
        if !pair.is_empty() {
            argv.splice(j..=j, expand(pair, help));
            argv.remove(i);
        }
    }
    argv
}

fn run_cli(mut cli: Cli) -> Result<i32> {
    let orig_cwd = env::current_dir().ok();
    let base = orig_cwd.clone().unwrap_or_else(|| PathBuf::from("."));
    let cwd = if let Some(dir) = cli.cwd {
        let abs = if dir.is_absolute() { dir } else { base.join(dir) };
        let canon = fs::canonicalize(&abs).map_err(|e| anyhow!("cannot change directory (-C) to '{}': {e}", abs.display()))?;
        if !canon.is_dir() {
            bail!("-C path '{}' is not a directory", canon.display());
        }
        env::set_current_dir(&canon).map_err(|e| anyhow!("cannot enter directory (-C) '{}': {e}", canon.display()))?;
        canon
    } else {
        base
    };
    // Accept explicit `-l <name>` as the workspace name for `close` and `fork` (never `LAYR_LINE`/cwd).
    use Cmd::*;
    match &mut cli.cmd {
        Close(c) if c.merged && cli.line.is_some() => {
            bail!("--merged cannot be combined with --line");
        }
        Close(c) if c.pod_id.is_none() && !c.merged && cli.line.is_some() => {
            let flag = cli.line.take().unwrap();
            match &mut c.name {
                Some(pos) if *pos != flag => bail!("conflicting workspace names: '{pos}' and --line '{flag}'"),
                None => c.name = Some(flag),
                _ => {}
            }
        }
        Fork(opts) if !opts.list && opts.name.is_none() && opts.pod_id.is_none() && !opts.restores_crash() => {
            if let Some(flag) = cli.line.take() {
                opts.name = Some(flag);
            }
        }
        _ => {}
    }
    let home_unset = cli.home.is_none();
    let mut ctx = CliCtx::explicit(cli.home, cli.project, cli.line, cli.json, cwd)?;
    let discover_mode = match &cli.cmd {
        Daemon { sub: DaemonCmd::Status { .. } } | Sys { sub: SysCmd::Doctor | SysCmd::Version } | New { .. } | Clone { .. } => {
            None
        }
        Daemon { .. } | Peer { .. } | Sys { sub: SysCmd::Update(_) | SysCmd::Gc { .. } } => Some((false, true)),
        Trust { sub }
            if !matches!(
                sub,
                TrustCmd::Gate { .. }
                    | TrustCmd::Remote {
                        sub: RemoteCmd::List
                            | RemoteCmd::Add(cmd_net::RemoteAddArgs { local: true, .. })
                            | RemoteCmd::Remove { local: true, .. }
                    }
            ) =>
        {
            Some((false, true))
        }
        Sys { sub: SysCmd::Config { sub: ConfigCmd::Get { key } | ConfigCmd::Set { key, .. } } }
            if cmd_vcs::author_config_field(key).is_some() =>
        {
            Some((false, true))
        }
        _ => Some((home_unset && layr_home_env().is_none(), false)),
    };
    if let Some((allow_infer, ignore_err)) = discover_mode {
        let res = ctx.discover_from_cwd(allow_infer);
        if !ignore_err {
            res?;
        }
    }
    let code = (|| -> Result<i32> {
        use crate::cmd_cache_seed::cmd_cache_seed_cc;
        use crate::cmd_cache_vol::{cmd_cache_mount, cmd_cache_publish, cmd_cache_status};
        use crate::cmd_collab::*;
        use crate::cmd_net::*;
        use crate::cmd_node::*;
        use crate::cmd_release::{cmd_release_publish, self_update_install};
        use crate::cmd_vcs::*;
        let ctx = &ctx;
        match cli.cmd {
            // Primary v2.3 Surface
            New { src, name, from_git, full, remote_name, priority } => {
                cmd_new(ctx, src, name, from_git, full, remote_name, priority)?
            }
            Fork(opts) => cmd_fork(ctx, opts)?,
            Close(args) => cmd_close(ctx, orig_cwd.as_deref(), args)?,
            Snap(opts) => return cmd_snap(ctx, opts),
            Status { all_overlaps, paths } => cmd_status(ctx, paths, all_overlaps)?,
            Diff(opts) => {
                let body = opts.render(ctx, false)?;
                if ctx.json {
                    output_json(body.trim_end_matches('\n'));
                } else {
                    print!("{body}");
                }
            }
            Log { revset, layer, limit, mut filter, path, oneline: _ } => {
                if let Some(p) = path {
                    filter.paths.insert(0, p);
                }
                cmd_log(ctx, revset, layer, limit, filter)?
            }
            Undo { checkpoints: true, .. } => cmd_checkpoint_list(ctx)?,
            Undo { log: true, limit, .. } => cmd_op_log(ctx, limit)?,
            Undo { checkpoint: Some(epoch), reason, .. } => cmd_checkpoint_rollback(ctx, Some(epoch), reason.as_deref())?,
            Undo { expected_op_id, reason, .. } => cmd_undo(ctx, expected_op_id, reason.as_deref())?,
            Run(opts) => return cmd_run_unified(ctx, opts),
            Layer { sub } => {
                use LayerCmd::*;
                match sub {
                    List => cmd_layer_list(ctx)?,
                    Create(args) => cmd_layer_create(ctx, args)?,
                    Grant { layer, peer_id } => cmd_layer_grant(ctx, layer, peer_id)?,
                    Rotate { layer } => cmd_layer_rotate(ctx, layer)?,
                }
            }
            Review { sub, change_id, verdict, body } => {
                use ReviewCmd::*;
                match sub {
                    Some(Open { rev, target, title, body, expect }) => cmd_change_open(ctx, rev, target, title, body, expect)?,
                    Some(List { status }) => cmd_change_list(ctx, status)?,
                    Some(Show { id }) => cmd_change_show(ctx, id)?,
                    Some(Close { id }) => cmd_change_close(ctx, id)?,
                    Some(Approve { change_id, body }) => cmd_review(ctx, change_id, "approve".into(), body)?,
                    Some(RequestChanges { change_id, body }) => cmd_review(ctx, change_id, "request-changes".into(), body)?,
                    Some(Comment(a)) => cmd_comment(ctx, a.target_id, a.body)?,
                    Some(Attach(a)) => cmd_screenshot(ctx, a.target_id, a.file, a.caption)?,
                    None => {
                        let cid = change_id.context("specify a subcommand (`layr review open|ls|approve|comment|attach`)")?;
                        cmd_review(ctx, cid, verdict, body)?;
                    }
                }
            }
            Land(opts) => return opts.run(ctx),
            Release { tag, rev, public_url, token_file, state, append, no_local, files } => {
                if !no_local {
                    cmd_release(ctx, tag.clone(), rev, files.clone())?;
                }
                if let Some(url) = public_url {
                    cmd_release_publish(ctx, tag, url, token_file, state, append, files)?;
                } else if no_local {
                    bail!("--no-local requires --public-url");
                }
            }
            Pull { remote, caches, fetch_only } => (if fetch_only { cmd_fetch } else { cmd_pull })(ctx, remote, caches)?,
            Push(opts) => cmd_push_unified(ctx, opts)?,
            Trust { sub } => {
                use TrustCmd::*;
                match sub {
                    Id => cmd_peer_id(ctx)?,
                    Invite { role, pair } => cmd_trust_invite(ctx, role, pair)?,
                    Pair(pair) => cmd_peer_serve(ctx, PeerServeOptions::for_pairing(pair, None))?,
                    Join { addr, code, layers } => cmd_peer_join(ctx, addr, code, layers)?,
                    Peers => cmd_peer_list(ctx)?,
                    Grant { peer_id, caps } => cmd_peer_grant(ctx, peer_id, caps)?,
                    Revoke { peer_id, caps, all, rotate_layers } => cmd_trust_revoke(ctx, peer_id, caps, all, rotate_layers)?,
                    Gate { ref_name, checks, require_review, clear } => {
                        cmd_protect(ctx, ref_name, checks, require_review, clear)?
                    }
                    Remote { sub } => {
                        use RemoteCmd::*;
                        match sub {
                            Add(args) => cmd_remote_add(ctx, args)?,
                            List => cmd_remote_list(ctx)?,
                            Remove { name, local } => cmd_remote_remove(ctx, name, local)?,
                        }
                    }
                }
            }
            Mcp { sub: McpCmd::Serve } => mcp::cmd_mcp_serve(ctx)?,
            Daemon { sub } => {
                use DaemonCmd::*;
                match sub {
                    Start(opts) => cmd_daemon_start(ctx, *opts)?,
                    Stop => cmd_host_stop(ctx)?,
                    Restart => lifecycle::restart(ctx)?,
                    Status { role, socket } => cmd_daemon_status(ctx, role, socket)?,
                }
            }
            Sys { sub } => {
                use SysCmd::*;
                match sub {
                    Gc { stats, grace_secs, max_cache_gb } => cmd_gc(ctx, stats, grace_secs, max_cache_gb)?,
                    Sweep(s) => cmd_cache_sweep(ctx, s.name, s.dry_run, s.grace_secs, s.trash_only, true)?,
                    Archive { names, inactive_days, apply, list } => cmd_archive(ctx, names, inactive_days, apply, list)?,
                    Restore { names } => cmd_restore(ctx, names)?,
                    Stats { reset } => cmd_cache_stats(ctx, reset)?,
                    Doctor => cmd_doctor(ctx)?,
                    Config { sub } => {
                        use ConfigCmd::*;
                        match sub {
                            Get { key } => cmd_config_get(ctx, key)?,
                            Set { key, value } => cmd_config_set(ctx, key, value)?,
                            List => cmd_config_list(ctx)?,
                        }
                    }
                    Update(args) => {
                        self_update_install(ctx, args)?;
                    }
                    Version => print_version(ctx)?,
                    Watch { once, interval_ms } => cmd_watch(ctx, once, interval_ms)?,
                }
            }
            Git { sub } => {
                use GitBridgeCmd::*;
                match sub {
                    Fsmonitor { version, token } => cmd_fsmonitor(ctx, version, token)?,
                    RevParse { rev, layer, short } => cmd_rev_parse(ctx, rev, layer, short)?,
                    Show { rev, layer } => cmd_show(ctx, rev, layer)?,
                    Blame { path, rev, layer } => cmd_blame(ctx, path, rev, layer)?,
                    Ref { sub } => {
                        use RefCmd::*;
                        match sub {
                            Set { name, rev, layer, immutable } => cmd_ref_set(ctx, name, rev, layer, immutable)?,
                            List { layer, prefix } => cmd_ref_list(ctx, layer, prefix)?,
                            Delete { name, layer } => cmd_ref_delete(ctx, name, layer)?,
                            Native { line_name } => cmd_ref_native(ctx, line_name)?,
                            Import { refs, immutable, dry_run } => cmd_ref_import(ctx, refs, immutable, dry_run)?,
                        }
                    }
                    Tag { name, rev } => cmd_tag(ctx, name, rev)?,
                    Stash { sub } => {
                        use StashCmd::*;
                        match sub {
                            Push { message } => cmd_stash_push(ctx, message)?,
                            Pop { stash_ref, stop } => cmd_stash_pop(ctx, stash_ref, stop.choice())?,
                            List => cmd_stash_list(ctx)?,
                        }
                    }
                    Rebase { onto, stop } => cmd_rebase(ctx, onto, stop.choice())?,
                    CherryPick { rev, stop } => {
                        run_single_commit_op(ctx, &rev, "Cherry-picked", stop.choice(), Repo::cherry_pick_with)?
                    }
                    Revert { rev, stop } => run_single_commit_op(ctx, &rev, "Reverted", stop.choice(), Repo::revert_with)?,
                }
            }
            Why { path, rev, lines, layer } => cmd_why(ctx, path, rev, lines, layer)?,

            // Remaining Legacy v2 Subcommands
            Merge { rev, queue, target, title, expect } => {
                return cmd_merge(
                    ctx,
                    Some(rev),
                    queue,
                    queue.then_some(target),
                    title,
                    expect,
                    LandExtra { allow_conflicts: true, ..Default::default() },
                );
            }
            Line { sub: LineCmd::Fork { dst, from_line } } => {
                let repo = ctx.open_repo()?;
                fork_line(&repo, dst, from_line.unwrap_or_else(|| ctx.active_line()), &[])?.emit(ctx, &repo, "Forked")?;
            }
            Checkpoint { sub: CheckpointCmd::Rollback { epoch } } => cmd_checkpoint_rollback(ctx, epoch, None)?,
            Cache { sub } => {
                use CacheCmd::*;
                match sub {
                    Mount(args) => cmd_cache_mount(ctx, args)?,
                    Publish(args) => cmd_cache_publish(ctx, args)?,
                    Unmount { pod_id, socket } => cmd_node_unmount(ctx, socket, pod_id)?,
                    Status { peer, socket } => cmd_cache_status(ctx, peer, socket)?,
                    Save { name, workspace, erofs, erofs_only } => {
                        return cmd_cache_save(ctx, name, workspace, erofs, erofs_only);
                    }
                    SaveExt4 { name, image_path, workspace } => cmd_cache_save_ext4(ctx, name, image_path, workspace)?,
                    Warm { name } => cmd_cache_warm(ctx, name)?,
                    FetchWarm(args) => cmd_cache_fetch_warm(ctx, args)?,
                    Stats { reset } => cmd_cache_stats(ctx, reset)?,
                    Sweep(s) => cmd_cache_sweep(ctx, s.name, s.dry_run, s.grace_secs, s.trash_only, false)?,
                    Clean => cmd_cache_clean(ctx)?,
                    Gc { max_gb, reachable: _, dry_run } => cmd_cache_gc(ctx, max_gb, dry_run)?,
                    Cc { args } => return cmd_cache_cc(ctx, args),
                    SeedCc(args) => cmd_cache_seed_cc(ctx, args)?,
                }
            }
            Bisect { good, bad, on_peer, command } => print_bisect(ctx, &execute_bisect(ctx, &good, &bad, on_peer, command)?)?,
            Queue { sub: QueueCmd::Add { change_id, expect } } => cmd_queue_add(ctx, change_id, expect)?,
            Node { sub: NodeCmd::Freeze { socket, pod_id, remote, push } } => cmd_node_freeze(ctx, socket, pod_id, remote, push)?,
            Image { sub: ImageCmd::Compose { layers, img } } => cmd_image_compose(ctx, layers, img)?,
            Snapshotter { sub: SnapshotterCmd::Serve { socket, root, node_socket, peer } } => {
                cmd_snapshotter_serve(socket, root, node_socket, peer)?
            }
            Memo { sub: MemoCmd::Run { name, options, remote, command } } => {
                return cmd_memo_run(ctx, name, options, remote, LeaseMode::Disabled, command);
            }
            Debug { sub } => match sub {
                DebugCmd::Freeze(args) => cmd_debug_freeze(ctx, args)?,
                DebugCmd::Restore { state_id, out, remote, socket, mount } => {
                    cmd_debug_restore(ctx, state_id, out, remote, socket, mount)?
                }
            },
            Peer { sub } => {
                use PeerCmd::*;
                match sub {
                    Status { peer } => cmd_peer_admin_status(ctx, peer)?,
                    Gc { peer } => cmd_peer_admin_gc(ctx, peer)?,
                    Prune { project, peer, cache, gc, delete_project } => {
                        cmd_peer_admin_prune(ctx, peer, project, cache, gc, delete_project)?
                    }
                }
            }
            Clone { source, project, lazy, remote_name, priority } => {
                cmd_clone(ctx, source, project, lazy, remote_name, priority)?
            }
        }
        Ok(0)
    })()?;
    if !ctx.json && orig_cwd.as_ref().is_some_and(|p| !p.exists()) {
        let dest = ctx.open_repo().map(|r| cmd_vcs::main_line_dir(&r)).unwrap_or_else(|_| "..".into());
        eprintln!("note: your shell's previous directory no longer exists; run `cd {}`", shell_quote_arg(&dest));
    }
    Ok(code)
}

fn matched_leaf_path(mut m: &clap::ArgMatches) -> String {
    let mut parts = vec![];
    while let Some((name, sub)) = m.subcommand() {
        parts.push(name);
        m = sub;
    }
    parts.join(" ")
}

fn main() -> ExitCode {
    if let Some(code) = maybe_dispatch_layr_cc() {
        return code;
    }
    if let Ok(exe) = env::current_exe() {
        set_layr_exe(exe);
    }
    let argv = normalize_legacy_argv(env::args().collect());
    refuse_git_commit(&argv);
    let matches = Cli::command().get_matches_from(&argv);
    let matched_cmd = matched_leaf_path(&matches);
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let json_mode = cli.json;
    JSON_MODE.store(json_mode, Ordering::Relaxed);
    let cost_out = cli.cost_out.take();
    if cost_out.is_some() {
        cost::enable();
        cost::inc(Cost::CliInvocations);
    }
    let res = run_cli(cli).and_then(|code| {
        if let Some(err) = OUTPUT_ERROR.get()
            && err.kind() != io::ErrorKind::BrokenPipe
        {
            bail!("writing stdout: {err}");
        }
        Ok(code)
    });
    if let Some(ref path) = cost_out
        && let Err(e) = cost::write_report(path, &matched_cmd)
    {
        eprintln!("error: write --cost-out {}: {e:#}", path.display());
        return ExitCode::from(1);
    }
    match res {
        Ok(code) => exit_code(code),
        Err(err) => {
            if json_mode {
                eprintln!("{}", serde_json::json!({ "ok": false, "error": format!("{err:#}") }));
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::from(if err.downcast_ref::<AmendRefused>().is_some() { 2 } else { 1 })
        }
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;
    use clap::CommandFactory;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn manifest_dir() -> PathBuf {
        std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    }

    /// Collect EVERY executable leaf path in `Cli::command()`, including hidden commands,
    /// plus executable non-leaf commands (like bare `layr review <id>`).
    fn collect_all_cli_leaves(cmd: &clap::Command, prefix: &[String], out: &mut BTreeSet<String>) {
        assert!(
            !cmd.is_allow_external_subcommands_set(),
            "external_subcommand on `{}` would bypass CLI cost contracts",
            if prefix.is_empty() { cmd.get_name().to_string() } else { prefix.join(" ") }
        );
        for sub in cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(sub.get_name().to_string());
            let has_children = sub.get_subcommands().any(|c| c.get_name() != "help");
            if has_children {
                if !sub.is_subcommand_required_set()
                    || sub.is_args_conflicts_with_subcommands_set()
                    || sub.get_positionals().next().is_some()
                {
                    out.insert(path.join(" "));
                }
                collect_all_cli_leaves(sub, &path, out);
            } else {
                out.insert(path.join(" "));
            }
        }
    }

    fn collect_cost_leaves(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                collect_cost_leaves(root, &p, out);
            } else if name != "mod.rs" && p.extension().and_then(|e| e.to_str()) == Some("rs") {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                let stem = rel.strip_suffix(".rs").unwrap();
                let mut parts: Vec<String> = stem.split('/').map(|s| s.replace('_', "-")).collect();
                if parts.last().map(String::as_str) == Some("-self") {
                    parts.pop();
                }
                out.insert(parts.join(" "));
            }
        }
    }

    #[test]
    fn every_cli_leaf_has_cost_contract_or_exemption() {
        let cmd = Cli::command();
        let mut leaves = BTreeSet::new();
        collect_all_cli_leaves(&cmd, &[], &mut leaves);
        assert!(!leaves.is_empty(), "Cli::command() returned no subcommands");

        let costs_dir = manifest_dir().join("tests/it/costs");
        let mut covered = BTreeSet::new();
        collect_cost_leaves(&costs_dir, &costs_dir, &mut covered);

        #[derive(serde::Deserialize)]
        struct ExemptFile {
            exempt: BTreeMap<String, String>,
        }
        let exempt_path = costs_dir.join("exempt.toml");
        let exempt_raw = fs::read_to_string(&exempt_path).unwrap_or_else(|e| panic!("read {}: {e}", exempt_path.display()));
        let exempt_map =
            toml::from_str::<ExemptFile>(&exempt_raw).unwrap_or_else(|e| panic!("parse {}: {e}", exempt_path.display())).exempt;
        const MAX_EXEMPT_LEAVES: usize = 14;
        assert!(
            exempt_map.len() <= MAX_EXEMPT_LEAVES,
            "exempt.toml grew past cap ({} > {MAX_EXEMPT_LEAVES}); write real cost contracts under tests/it/costs/ instead",
            exempt_map.len(),
        );
        for (leaf, reason) in &exempt_map {
            assert!(!reason.trim().is_empty(), "exempt.toml entry `{leaf}` must give a non-empty reason");
        }
        let exempt: BTreeSet<String> = exempt_map.into_keys().collect();

        let overlap: Vec<&String> = covered.intersection(&exempt).collect();
        assert!(overlap.is_empty(), "leaves in BOTH tests/it/costs/ and exempt.toml: {overlap:?}");

        let actual: BTreeSet<String> = covered.union(&exempt).cloned().collect();
        let missing: Vec<&String> = leaves.difference(&actual).collect();
        let stale: Vec<&String> = actual.difference(&leaves).collect();
        assert!(
            missing.is_empty() && stale.is_empty(),
            "tests/it/costs/ + exempt.toml must match Cli::command() leaves 1:1.\nMissing ({}): {missing:#?}\nStale ({}): {stale:#?}",
            missing.len(),
            stale.len()
        );
    }

    /// Verify that `layr --help`'s `Commands:` listing stays 1:1 with `Cli::command()`'s
    /// visible top-level subcommands, anchoring the runtime cost-contract matrix in
    /// `tests/it/scenarios/vcs/lines/cost_contracts.rs`.
    #[test]
    fn cli_help_lists_every_visible_top_level_command() {
        let mut cmd = Cli::command();
        let expected: BTreeSet<String> = cmd
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(|sub| sub.get_name().to_string())
            .collect();
        let help = cmd.render_long_help().to_string();
        let listed: BTreeSet<String> = help
            .lines()
            .skip_while(|l| l.trim() != "Commands:")
            .skip(1)
            .take_while(|l| !l.trim().is_empty())
            .filter_map(|l| l.split_whitespace().next())
            .filter(|&name| name != "help")
            .map(str::to_owned)
            .collect();
        assert_eq!(listed, expected, "layr --help Commands: section drifted from Cli::command()");
    }

    #[test]
    fn legacy_alias_safety_matrix() {
        let parse = |args: &[&str]| {
            let norm = normalize_legacy_argv(args.iter().map(|s| s.to_string()).collect());
            Cli::try_parse_from(norm)
        };
        // Safety: missing required args MUST fail instead of mutating or listing workspaces.
        assert!(parse(&["layr", "node", "unmount", "myline"]).is_err(), "node unmount <name> must NOT close a workspace");
        assert!(parse(&["layr", "node", "unmount", "myline", "--force"]).is_err());
        assert!(parse(&["layr", "node", "mount"]).is_err(), "bare node mount must NOT list workspaces");
        assert!(parse(&["layr", "node", "mount", "foo"]).is_err(), "node mount <name> must NOT fork a workspace");
        assert!(parse(&["layr", "line", "new"]).is_err(), "bare line new must NOT list workspaces");
        assert!(parse(&["layr", "line", "new", "--from", "main"]).is_err(), "flag value must NOT count as line name");

        // Positive: valid legacy forms still parse into their exact canonical commands.
        assert!(
            matches!(parse(&["layr", "node", "unmount", "--pod-id", "p1"]).unwrap().cmd, Cmd::Close(ref c) if c.pod_id.as_deref() == Some("p1"))
        );
        assert!(
            matches!(parse(&["layr", "node", "mount", "--pod-id", "p1"]).unwrap().cmd, Cmd::Fork(ref o) if o.pod_id.as_deref() == Some("p1"))
        );
        assert!(
            matches!(parse(&["layr", "line", "new", "feat"]).unwrap().cmd, Cmd::Fork(ref o) if o.name.as_deref() == Some("feat"))
        );
        assert!(
            matches!(parse(&["layr", "line", "new", "--from", "main", "feat"]).unwrap().cmd, Cmd::Fork(ref o) if o.name.as_deref() == Some("feat") && o.from.as_deref() == Some("main"))
        );
        assert!(matches!(parse(&["layr", "line", "list"]).unwrap().cmd, Cmd::Fork(ref o) if o.list));
        assert!(
            matches!(parse(&["layr", "line", "delete", "feat"]).unwrap().cmd, Cmd::Close(ref c) if c.name.as_deref() == Some("feat"))
        );
        assert!(matches!(parse(&["layr", "host", "start"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Start(_) }));
        assert!(matches!(parse(&["layr", "host", "stop"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Stop }));
        assert!(matches!(parse(&["layr", "host", "status"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Status { .. } }));
        assert!(matches!(parse(&["layr", "peer", "serve"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Start(_) }));
        assert!(matches!(parse(&["layr", "node", "serve"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Start(_) }));
        assert!(matches!(parse(&["layr", "node", "status"]).unwrap().cmd, Cmd::Daemon { sub: DaemonCmd::Status { .. } }));
        assert!(matches!(parse(&["layr", "checkpoint", "save", "-m", "cp"]).unwrap().cmd, Cmd::Snap(ref o) if o.checkpoint));
        assert!(matches!(parse(&["layr", "checkpoint", "list"]).unwrap().cmd, Cmd::Undo { checkpoints: true, .. }));
        assert!(matches!(parse(&["layr", "queue", "list"]).unwrap().cmd, Cmd::Land(_)));
        assert_eq!(
            normalize_legacy_argv(vec!["layr".into(), "queue".into(), "list".into()]),
            vec!["layr", "land", "--list-queue"]
        );
        assert!(matches!(parse(&["layr", "queue", "run"]).unwrap().cmd, Cmd::Land(_)));
        assert_eq!(normalize_legacy_argv(vec!["layr".into(), "queue".into(), "run".into()]), vec!["layr", "land", "--drain"]);
        // Help forms for bare `host` and `help host` parse via Clap alias to `daemon`.
        assert_eq!(parse(&["layr", "host", "--help"]).unwrap_err().kind(), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(parse(&["layr", "help", "host"]).unwrap_err().kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(matches!(parse(&["layr", "init", "demo"]).unwrap().cmd, Cmd::New { src: Some(ref s), .. } if s == "demo"));
        assert_eq!(parse(&["layr", "help", "init"]).unwrap_err().kind(), clap::error::ErrorKind::DisplayHelp);
        for alias in ["rm", "delete", "drop", "remove"] {
            assert!(
                matches!(parse(&["layr", alias, "feat", "--force"]).unwrap().cmd, Cmd::Close(ref c) if c.name.as_deref() == Some("feat") && c.force)
            );
            assert_eq!(parse(&["layr", alias, "-l", "feat"]).unwrap().line.as_deref(), Some("feat"));
            for help_args in [&["layr", "help", alias][..], &["layr", alias, "--help"]] {
                let err = parse(help_args).unwrap_err();
                assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp, "{help_args:?}");
                assert!(err.to_string().contains("Remove a workspace"), "{help_args:?}");
            }
        }
        // Land accepts `--into` as alias of `--target`, and `fork`/`close` accept `-l`.
        assert!(matches!(parse(&["layr", "land", "--into", "main"]).unwrap().cmd, Cmd::Land(_)));
        assert_eq!(parse(&["layr", "close", "-l", "feat"]).unwrap().line.as_deref(), Some("feat"));
        assert_eq!(parse(&["layr", "fork", "-l", "feat", "--from", "main"]).unwrap().line.as_deref(), Some("feat"));
        // UX uniformity & guardrails: `list`, `run --rev`, `run --remote` hint, `run --mount` hint, `fork --mode`, `close --merged`.
        assert!(matches!(parse(&["layr", "list"]).unwrap().cmd, Cmd::Fork(ref o) if o.list));
        assert!(
            matches!(parse(&["layr", "run", "--rev", "main", "--", "echo", "--rev", "x"]).unwrap().cmd, Cmd::Run(ref o) if o.rev_flag.as_deref() == Some("main") && o.command == ["echo", "--rev", "x"])
        );
        assert!(
            matches!(parse(&["layr", "-p", "demo", "--json", "run", "--rev=main", "--", "true"]).unwrap().cmd, Cmd::Run(ref o) if o.rev_flag.as_deref() == Some("main"))
        );
        for bad in [
            &["layr", "run", "--rev", "--check", "fast"][..],
            &["layr", "run", "--rev", "--", "true"],
            &["layr", "run", "foo", "--rev", "bar", "--", "true"],
            &["layr", "run", "--rev=a", "--rev=b", "--", "true"],
            &["layr", "close", "--merged", "feat"],
            &["layr", "close", "--merged", "--force"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?} must be rejected");
        }
        let Cmd::Run(remote_run) = parse(&["layr", "run", "--remote", "hub", "--", "true"]).unwrap().cmd else { unreachable!() };
        assert!(remote_run.validate().unwrap_err().to_string().contains("--on <peer>"));
        for ok_remote in [
            &["layr", "run", "--memo", "k", "--remote", "peer://h:1", "--", "true"][..],
            &["layr", "run", "--freeze-on-fail", "--remote", "peer://h:1", "--", "true"],
        ] {
            let Cmd::Run(r) = parse(ok_remote).unwrap().cmd else { unreachable!() };
            assert!(r.validate().is_ok(), "{ok_remote:?} must validate");
        }
        let Cmd::Run(bad_bisect) =
            parse(&["layr", "run", "--bisect", "a..b", "--freeze-on-fail", "--remote", "hub", "--", "true"]).unwrap().cmd
        else {
            unreachable!()
        };
        assert!(bad_bisect.validate().is_err());
        for m in [
            &["layr", "run", "--mount", "cargo", "--", "true"][..],
            &["layr", "run", "--mount=cargo", "--", "true"],
            &["layr", "run", "--mount", "--", "true"],
        ] {
            let Cmd::Run(mr) = parse(m).unwrap().cmd else { unreachable!() };
            assert!(mr.validate().unwrap_err().to_string().contains("auto-mounts"), "{m:?}");
        }
        let Cmd::Fork(bad_mode) = parse(&["layr", "fork", "w1", "--mode", "native"]).unwrap().cmd else { unreachable!() };
        let mode_err = bad_mode.validate().unwrap_err().to_string();
        assert!(mode_err.contains("--pod-id") && !mode_err.contains("crash:<id>"), "{mode_err}");
        let Cmd::Fork(bad_pod) = parse(&["layr", "fork", "w1", "--pod-id", "p1"]).unwrap().cmd else { unreachable!() };
        assert!(bad_pod.validate().is_err());
        let Cmd::Fork(bad_crash) = parse(&["layr", "fork", "--from", "crash:abc", "--mode", "native"]).unwrap().cmd else {
            unreachable!()
        };
        assert!(bad_crash.validate().unwrap_err().to_string().contains("--pod-id"));
        assert!(matches!(parse(&["layr", "close", "--merged"]).unwrap().cmd, Cmd::Close(ref c) if c.merged));
    }

    #[test]
    fn cli_clap_debug_assert_and_daemon_start_parse() {
        Cli::command().debug_assert();
        Cli::try_parse_from([
            "layr",
            "daemon",
            "start",
            "--role",
            "peer",
            "--listen",
            "0.0.0.0:7780",
            "--keep-cache-entries",
            "15",
            "--max-action-cache-mb",
            "20480",
            "--max-pool-gb",
            "90",
            "--max-entry-gb",
            "32",
            "--max-project-gb",
            "45",
            "--gc-watermark-percent",
            "85",
            "--gc-interval-secs",
            "3600",
            "--gc-grace-secs",
            "1800",
            "--prewarm-pool",
        ])
        .expect("peer daemon start flags must parse");
        Cli::try_parse_from([
            "layr",
            "daemon",
            "start",
            "--role",
            "node",
            "--socket",
            "/mnt/layr-run/api.sock",
            "--data-root",
            "/tmp/data",
            "--mount-root",
            "/mnt/layr-run/mounts",
            "--peer",
            "peer://127.0.0.1:7780",
            "--mem-cache-mb",
            "1024",
            "--uid",
            "1001",
            "--gid",
            "1001",
            "--snapshotter-socket",
            "/run/layr/snapshotter.sock",
            "--snapshotter-root",
            "/tmp/snap",
            "--drain-timeout-secs",
            "60",
        ])
        .expect("node daemon start flags must parse");
    }
}
