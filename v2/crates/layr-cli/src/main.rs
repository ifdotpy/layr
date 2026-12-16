// A downstream reader (e.g. head) may close stdout while a command still has
// cleanup to do. Stop writing, finish the command, then report real I/O errors.
// Protocol streams (MCP, host sockets) keep their own error handling.
static OUTPUT_ERROR: std::sync::OnceLock<std::io::Error> = std::sync::OnceLock::new();

fn output(write: impl FnOnce(&mut std::io::StdoutLock<'_>) -> std::io::Result<()>) {
    if OUTPUT_ERROR.get().is_none() && let Err(err) = write(&mut std::io::stdout().lock()) {
        let _ = OUTPUT_ERROR.set(err);
    }
}

macro_rules! println {
    ($($arg:tt)*) => { crate::output(|out| { use std::io::Write as _; writeln!(out, $($arg)*) }) };
}
macro_rules! print {
    ($($arg:tt)*) => { crate::output(|out| { use std::io::Write as _; write!(out, $($arg)*) }) };
}

mod cc_daemon;
mod cmd_collab;
mod cmd_net;
mod cmd_node;
mod cmd_release;
mod cmd_surface;
mod cmd_vcs;
mod context;
mod host_vfs;
mod import_v1;
mod experiment;
mod jobs;
mod mcp;
mod sync_loop;

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use context::CliCtx;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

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
    /// Create project or open remote (`peer://`, `git://`, `s3://`)
    New {
        src: Option<String>,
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
    /// Create or list workspaces from a revision, live line or retained run
    #[command(after_help = "Use the run.id from a local work check to try an edit on the same input.\n  layr fork trial --from run:<id>")]
    Fork(cmd_surface::ForkOptions),
    /// Remove a workspace (pass `--reason` to record rejected approach for `why`)
    Close {
        name: Option<String>,
        /// Force close with dirty files
        #[arg(long)]
        force: bool,
        /// Rejection reason recorded for `layr why`
        #[arg(long)]
        reason: Option<String>,
        /// Close only if the line's `main` head matches this full commit OID
        #[arg(long = "expect-tip")]
        expect_tip: Option<String>,
        #[arg(long, hide_short_help = true, help_heading = "Advanced")]
        pod_id: Option<String>,
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET, hide_short_help = true, help_heading = "Advanced")]
        socket: PathBuf,
    },
    /// Commit code (`-m`), save 1ms checkpoint (no msg), or snapshot `--artifact`
    #[command(visible_alias = "commit")]
    Snap(cmd_surface::SnapOptions),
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
        #[arg(long)]
        author: Option<String>,
        /// On/after date (`YYYY-MM-DD`, RFC3339, unix, or `24h`/`7d`)
        #[arg(long)]
        since: Option<String>,
        /// On/before date
        #[arg(long)]
        until: Option<String>,
        /// Substring in commit message
        #[arg(long)]
        grep: Option<String>,
        /// Commits changing string occurrences
        #[arg(short = 'S', long = "pickaxe")]
        pickaxe: Option<String>,
        /// File or folder prefix
        #[arg(long = "path", alias = "dir")]
        path: Option<String>,
        /// Accepted for Git muscle memory (compact one-line format is already the default)
        #[arg(long, hide = true)]
        oneline: bool,
        #[arg(last = true)]
        paths: Vec<String>,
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
       layr run --id ID [--wait | --cancel] [--cursor BYTE | --artifact PATH]

Compare working files (defaults to HEAD)
  --compare REV    Show new and existing diagnostics
  --minimize SUBSTR Isolate edits reproducing a failure substring (64 runs max)

Jobs
  --bg             Return a pinned run ID
  --id ID --compare ID   Compare two recorded runs
  --bisect GOOD..BAD     Locate a failing revision

Execution
  --sandbox  --no-net  --no-private  --keep  --save-caches  --freeze-on-fail
  --exclusive  --slots N  --no-lease  --on PEER  --remote NAME  --socket PATH
  --memo KEY  --env-key KEY  --exclude PATH  --input PATH  --cache-failures  --no-cache

Global
  -p, --project NAME  -l, --line NAME  --home DIR  --workspace DIR  --json  -h, --help"#)]
    Run(cmd_surface::UnifiedRunOptions),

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
    Land(cmd_surface::LandOptions),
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
    /// Pull from remote (`peer://`, `s3://`, `git://`)
    Pull {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
        #[arg(long)]
        fetch_only: bool,
    },
    /// Push to remote (`git://` zero-leak, `peer://`, `s3://`, `oci://`)
    Push {
        remote: Option<String>,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long)]
        caches: bool,
        #[arg(long)]
        tags: bool,
        #[arg(long)]
        all: bool,
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
        /// Git remotes only: push the current line's head to `refs/heads/<BRANCH>` (for a PR)
        #[arg(long)]
        branch: Option<String>,
        /// With `--branch`: allow a non-fast-forward update (with lease)
        #[arg(long, requires = "branch")]
        force: bool,
        #[arg(long)]
        keep_cache_entries: Option<usize>,
        #[arg(long = "from", hide_short_help = true, help_heading = "Advanced")]
        from_dirs: Vec<PathBuf>,
        #[command(flatten)]
        oci: cmd_surface::PushOciArgs,
    },

    // =========================================================================
    // 6. Trust, Unified Daemon, Maintenance & Git Plumbing
    // =========================================================================
    /// Identity, pairing, gates, and remotes (`id`, `pair`, `gate`, `remote`)
    Trust {
        #[command(subcommand)]
        sub: TrustCmd,
    },
    /// Background daemon (`start --role local|peer|node`, `restart`, `stop`, `status`)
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
    Cache {
        #[command(subcommand)]
        sub: CacheCmd,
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
    Comment {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        body: String,
    },
    #[command(hide = true)]
    Screenshot {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "")]
        caption: String,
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
    #[command(hide = true)]
    Host {
        #[command(subcommand)]
        sub: HostCmd,
    },
}

// =============================================================================
// Primary v2.3 Subcommand Trees
// =============================================================================

#[derive(Subcommand, Debug)]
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
    /// Attach a signed comment to a change or commit
    Comment {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        body: String,
    },
    /// Attach a signed file/screenshot blob to a change or commit
    Attach {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "")]
        caption: String,
    },
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    /// Serve Layr tools over newline-delimited JSON-RPC 2.0 on stdin/stdout
    Serve,
}

#[derive(Subcommand, Debug)]
enum TrustCmd {
    /// Show this machine's Ed25519/X25519 peer identity
    Id,
    /// Create a role-scoped one-time invite (`--role contributor|reader|admin`) without sharing `layer:*` by default
    Invite {
        /// Preset capability role: `reader` (`read`), `contributor` (`read,write`), or `admin` (`read,write,run`)
        #[arg(long, default_value = "contributor")]
        role: String,
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        ttl: u64,
        #[arg(long)]
        pair_project: Option<String>,
    },
    /// Start a one-time LAN pairing session (`peer serve --pair`)
    Pair {
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        ttl: u64,
        #[arg(long)]
        pair_project: Option<String>,
    },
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

#[derive(Subcommand, Debug)]
enum DaemonCmd {
    /// Start the unified Layr daemon (`--role local | peer | node`)
    Start(cmd_surface::DaemonStartOptions),
    /// Start the current binary and keep existing mounts on their original host until closed
    Restart,
    /// Stop the running local daemon
    Stop,
    /// Show daemon health, active mounts, and node NVMe pool stats
    Status {
        /// Optional daemon role filter (`local` or `node`); omit to check both
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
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
    /// Sweep stale build-cache artifacts and state left by finished runs
    Sweep {
        name: Option<String>,
        /// List what would be removed; remove nothing
        #[arg(long)]
        dry_run: bool,
        /// Keep run state younger than this many seconds
        #[arg(long, default_value_t = 3600)]
        grace_secs: u64,
    },
    /// Show build-cache and action-cache stats
    Stats,
    /// Diagnose storage, identity, Git interop, and VFS
    Doctor,
    /// Inspect or update `layr.toml` checks/settings and commit author (`user.name`, `user.email`)
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    /// Self-update `layr` with SHA-256 verification
    Update {
        #[arg(long, default_value = "https://cloud.layr.ws/p/layr")]
        source: String,
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        check: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        target: Option<PathBuf>,
    },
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

#[derive(clap::Args, Debug)]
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
        if self.stop_on_conflicts { Some(true) } else if self.no_stop_on_conflicts { Some(false) } else { None }
    }
}

#[derive(Subcommand, Debug)]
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
    /// Migrate a Layr v1 store or Git repo into Layr v2
    #[command(alias = "migrate-v1")]
    ImportV1(import_v1::MigrateV1Options),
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
    Tag {
        name: Option<String>,
        rev: Option<String>,
    },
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

#[derive(Subcommand, Debug)]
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

#[derive(Subcommand, Debug)]
enum LineCmd {
    New {
        name: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        attach: Option<PathBuf>,
        #[arg(long)]
        no_private: bool,
        #[arg(long)]
        read_only: bool,
        #[arg(long = "allow-write", value_delimiter = ',')]
        allow_write: Vec<String>,
        #[arg(long = "deny-write", value_delimiter = ',')]
        deny_write: Vec<String>,
    },
    List,
    Delete {
        name: String,
        #[arg(long)]
        force: bool,
        /// Refuse to close unless the line's main tip matches this 40-char commit OID
        #[arg(long = "expect-tip")]
        expect_tip: Option<String>,
    },
    Fork {
        dst: String,
        #[arg(long)]
        from_line: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum CheckpointCmd {
    Save {
        #[arg(short = 'm', long)]
        message: Option<String>,
    },
    Rollback {
        epoch: Option<u32>,
    },
    List,
}

#[derive(Subcommand, Debug)]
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
}

#[derive(Subcommand, Debug)]
enum LayerCmd {
    /// List configured layers and their visibility/remotes
    #[command(alias = "ls")]
    List,
    /// Create a stacked Git-backed (`--visibility git`), E2EE private (`--visibility private`), or E2EE asset (`--visibility asset`) layer
    Create {
        name: String,
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,
        /// Dedicated Git remote URL for a Git-backed stacked access layer (`visibility = "git"`, ADR-0009)
        #[arg(long)]
        remote: Option<String>,
        /// Layer visibility: `git` (dedicated Git remote), `private` (client-side AEAD encrypted), or `asset` (E2EE large-asset layer)
        #[arg(long)]
        visibility: Option<String>,
        /// Shorthand alias for `--visibility private`
        #[arg(long, hide = true)]
        encrypted: bool,
        /// Import an existing local Git repository into a `visibility = "git"` layer
        #[arg(long)]
        from_git: Option<PathBuf>,
        /// Optional local cache limit in GiB for `visibility = "asset"` layers
        #[arg(long)]
        max_cache_gb: Option<u64>,
    },
    /// Grant a peer access to a layer (`layer:<name>`)
    Grant { layer: String, peer_id: String },
    /// Rotate and sign the active E2EE key for a private/asset layer for all authorized peers
    Rotate { layer: String },
    /// Pin a path or glob in a layer so it stays hydrated locally
    Pin { layer: String, path_glob: String },
    /// Unpin a previously pinned path or glob in a layer
    Unpin { layer: String, path_glob: String },
    /// List pinned paths/globs (optionally filtered to a single layer)
    Pins { layer: Option<String> },
}

#[derive(Subcommand, Debug)]
enum CacheCmd {
    Save {
        name: Option<String>,
        #[arg(long)]
        sweep: bool,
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
    Warm { name: Option<String> },
    FetchWarm {
        name: Option<String>,
        #[arg(long)]
        remote: String,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        cache_path: Option<String>,
        #[arg(long)]
        adapter: Option<String>,
        #[arg(long)]
        no_fallback_latest: bool,
    },
    Stats,
    /// Sweep stale build-cache artifacts and state left by finished runs
    Sweep {
        name: Option<String>,
        /// List what would be removed; remove nothing
        #[arg(long)]
        dry_run: bool,
        /// Keep run state younger than this many seconds
        #[arg(long, default_value_t = 3600)]
        grace_secs: u64,
    },
    Clean,
    Gc {
        #[arg(long, default_value_t = 20)]
        max_gb: u64,
    },
    Cc {
        #[arg(last = true)]
        args: Vec<String>,
    },
    Retest {
        test_name: String,
        #[arg(long = "input")]
        inputs: Vec<PathBuf>,
        #[arg(last = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum QueueCmd {
    Add {
        change_id: String,
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
    List,
    Run {
        #[arg(long)]
        speculative: bool,
        #[arg(long, default_value_t = 4)]
        max_parallel: usize,
        #[arg(long = "peers", value_delimiter = ',')]
        peers: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum NodeCmd {
    Serve(cmd_surface::NodeServeArgs),
    Mount {
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value = layr_node::client::DEFAULT_CACHE_NAME)]
        cache_name: String,
        #[arg(long, default_value = "target")]
        target_path: String,
        #[arg(long)]
        pod_id: String,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        s3: Option<String>,
        #[arg(long)]
        tree_id: Option<String>,
        #[arg(long = "from-state")]
        from_state: Option<String>,
        #[arg(long = "extra-lower")]
        extra_lower: Vec<String>,
        #[arg(long, default_value = "erofs-overlay")]
        mode: String,
        #[arg(long)]
        skip_git_mtime_sync: bool,
    },
    Unmount {
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
    },
    Freeze {
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        push: bool,
    },
    Status {
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum ImageCmd {
    Compose {
        #[arg(long = "layer", required = true)]
        layers: Vec<PathBuf>,
        #[command(flatten)]
        img: cmd_surface::ImageSpecArgs,
    },
}

#[derive(Subcommand, Debug)]
enum SnapshotterCmd {
    Serve {
        #[arg(long, default_value = "/run/layr/snapshotter.sock")]
        socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr-snapshotter")]
        root: PathBuf,
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        node_socket: PathBuf,
        #[arg(long)]
        peer: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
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

#[derive(Subcommand, Debug)]
enum DebugCmd {
    Freeze {
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        pod_id: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        exit_code: Option<i32>,
        #[arg(long)]
        notes: Option<String>,
        #[arg(long)]
        remote: Option<String>,
    },
    Restore {
        state_id: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long, default_value = layr_node::client::DEFAULT_NODE_SOCKET)]
        socket: PathBuf,
        #[arg(long)]
        mount: bool,
    },
}

#[derive(Subcommand, Debug)]
enum PeerCmd {
    Id,
    Serve(cmd_net::PeerServeOptions),
    Join {
        addr: String,
        code: String,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
    },
    List,
    Grant {
        peer_id: String,
        #[arg(value_delimiter = ',')]
        caps: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum RemoteCmd {
    Add {
        name: String,
        url: String,
        #[arg(long, default_value_t = 50)]
        priority: u32,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long, default_value = "auto")]
        caches: String,
        /// Sync cadence: `manual` (default) or `continuous` (background event-driven daemon sync)
        #[arg(long, default_value = "manual")]
        sync: String,
        #[arg(long)]
        local: bool,
    },
    #[command(alias = "ls")]
    List,
    #[command(alias = "rm")]
    Remove {
        name: String,
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand, Debug)]
enum HostCmd {
    Start {
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        #[arg(long)]
        autoupdate: bool,
        #[arg(long, default_value_t = 86400)]
        autoupdate_interval_secs: u64,
    },
    Status,
    Stop,
}

#[derive(Subcommand, Debug)]
enum ConfigCmd {
    /// Get a check command or setting by key (e.g. `check.fast`)
    Get { key: String },
    /// Set a check command or setting by key (e.g. `check.fast "tools/check-fast"`)
    Set { key: String, value: String },
    /// List project configuration (`layr.toml`)
    #[command(alias = "ls")]
    List,
}

fn maybe_dispatch_layr_cc() -> Option<ExitCode> {
    let mut args = env::args();
    let argv0 = args.next()?;
    let bin_name = std::path::Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let is_cc = bin_name == "layr-cc" || bin_name == "layr2-cc";
    let is_rustc = bin_name == "layr-rustc" || bin_name == "layr2-rustc";
    if !is_cc && !is_rustc {
        return None;
    }
    let compiler_args: Vec<String> = args.collect();
    // The first argument is the compiler, so these never hide a compile.
    match compiler_args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("{bin_name} {}", env!("CARGO_PKG_VERSION"));
            return Some(ExitCode::SUCCESS);
        }
        Some("--help" | "-h") | None => {
            let kind = if is_rustc { "rustc" } else { "C, C++ or Objective-C compiler" };
            println!("Usage: {bin_name} <compiler> [args...]\n");
            println!("Runs the {kind} through the Layr compile cache of the current project.");
            println!("Uncacheable commands run unchanged and count as passthroughs.");
            println!("  LAYR_CC_EXPLAIN=1   print 'layr-cc: passthrough: <reason>' on stderr for each one");
            println!("  layr sys stats      shows the top passthrough reasons of the project");
            return Some(if compiler_args.is_empty() { ExitCode::from(2) } else { ExitCode::SUCCESS });
        }
        _ => {}
    }

    // Fast path: resolve `(home, project)` without opening SQLite when `LAYR_PROJECT` is set,
    // and try the local compiler socket before opening the cache in this process.
    let fast_home = layr_core::layr_home();
    let env_project = env::var("LAYR_PROJECT").ok().filter(|s| !s.trim().is_empty());
    let (home, project_opt) = if let Some(p) = env_project {
        (fast_home, Some(p))
    } else {
        match CliCtx::resolve(None, None, None, false) {
            Ok(c) => {
                let p = c.require_project().ok();
                (c.home, p)
            }
            Err(e) => {
                eprintln!("{bin_name}: {e}");
                return Some(ExitCode::from(1));
            }
        }
    };

    if let Some(ref project) = project_opt {
        let daemon_code = if is_rustc {
            cc_daemon::try_exec_rustc_via_cc_daemon(&home, project, &compiler_args)
        } else {
            cc_daemon::try_exec_via_cc_daemon(&home, project, &compiler_args)
        };
        if let Some(code) = daemon_code {
            return Some(ExitCode::from(code.clamp(0, 255) as u8));
        }
    }

    let code = match project_opt
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no project"))
        .and_then(|p| {
            let mut repo = layr_core::Repo::open(&home, p)?;
            if let Ok(cascade) = layr_net::ReadThroughCascade::from_repo(&repo) {
                if !cascade.is_empty() {
                    repo.pool = repo.pool.with_fetcher(std::sync::Arc::new(cascade));
                }
            }
            Ok(repo)
        }) {
        Ok(repo) => {
            let remote = layr_net::PeerActionCache::from_repo(&repo).ok().flatten();
            let remote_ref = remote
                .as_ref()
                .map(|r| r as &dyn layr_cache::ActionCacheRemote);
            if is_rustc {
                layr_cache::RustcActionCache::exec_rustc_with_remote(
                    &repo.pool,
                    &repo.db,
                    &compiler_args,
                    remote_ref,
                )
            } else {
                layr_cache::ActionCache::exec_compiler_with_remote(
                    &repo.pool,
                    &repo.db,
                    &compiler_args,
                    remote_ref,
                )
            }
        }
        Err(_) => {
            // Outside a Layr project, run the underlying compiler transparently so builds never break!
            if compiler_args.is_empty() {
                1
            } else {
                std::process::Command::new(&compiler_args[0])
                    .args(&compiler_args[1..])
                    .status()
                    .map(|s| s.code().unwrap_or(1))
                    .unwrap_or(1)
            }
        }
    };
    Some(ExitCode::from(code.clamp(0, 255) as u8))
}

/// Rewrite 1:1 legacy top-level aliases into their canonical v2.3 subcommand paths before clap parses.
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
            || a.starts_with("--home=")
            || a.starts_with("--project=")
            || a.starts_with("--line=")
            || a.starts_with("--cwd=")
            || a.starts_with("--cost-out=")
            || (a.starts_with("-p") && a.len() > 2)
            || (a.starts_with("-l") && a.len() > 2)
            || (a.starts_with("-C") && a.len() > 2)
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
    if argv[i] != "git" { return; }
    let Some(j) = skip_global_flags(argv, i + 1) else { return };
    if argv[j] == "commit" {
        use clap::CommandFactory;
        Cli::command()
            .error(
                clap::error::ErrorKind::InvalidSubcommand,
                "`layr git commit` is not a command; use `layr snap -m <message>` (or `layr snap --amend -m <message>`)",
            )
            .exit();
    }
}

/// Keeps 100% backwards compatibility without duplicating subcommand trees in `enum Cmd`.
fn normalize_legacy_argv(argv: Vec<String>) -> Vec<String> {
    let Some(i) = skip_global_flags(&argv, 1) else {
        return argv;
    };
    let sub = argv[i].as_str();
    // Normalize Git-style `layr log -5` -> `layr log -n 5` so numeric short limits work seamlessly.
    if sub == "log" {
        let mut out = Vec::with_capacity(argv.len() + 1);
        out.extend_from_slice(&argv[..=i]);
        for arg in &argv[i + 1..] {
            if let Some(digits) = arg.strip_prefix('-') {
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    out.push("-n".to_string());
                    out.push(digits.to_string());
                    continue;
                }
            }
            out.push(arg.clone());
        }
        return out;
    }
    let single: Option<&[&str]> = match sub {
        "show" | "blame" | "rebase" | "stash" | "cherry-pick" | "revert" | "ref" | "tag"
        | "fsmonitor" | "rev-parse" | "import-v1" | "migrate-v1" => Some(&["git", sub]),
        "protect" => Some(&["trust", "gate"]),
        "remote" => Some(&["trust", "remote"]),
        "update" | "self-update" | "upgrade" => Some(&["sys", "update"]),
        "watch" | "version" | "doctor" | "gc" | "config" => Some(&["sys", sub]),
        "init" => Some(&["new"]),
        "fetch" => Some(&["pull", "--fetch-only"]),
        _ => None,
    };
    if let Some(prefix) = single {
        let mut out = Vec::with_capacity(argv.len() + prefix.len());
        out.extend_from_slice(&argv[..i]);
        out.extend(prefix.iter().map(|s| (*s).to_string()));
        out.extend_from_slice(&argv[i + 1..]);
        return out;
    }
    if matches!(sub, "op" | "change") {
        let Some(j) = skip_global_flags(&argv, i + 1) else {
            return argv;
        };
        let pair: Option<&[&str]> = match (sub, argv[j].as_str()) {
            ("op", "log") => Some(&["undo", "--log"]),
            ("change", "open") => Some(&["review", "open"]),
            ("change", "list" | "ls") => Some(&["review", "ls"]),
            ("change", "show") => Some(&["review", "show"]),
            ("change", "close") => Some(&["review", "close"]),
            _ => None,
        };
        if let Some(prefix) = pair {
            let mut out = Vec::with_capacity(argv.len() + prefix.len());
            out.extend_from_slice(&argv[..i]);
            out.extend_from_slice(&argv[i + 1..j]);
            out.extend(prefix.iter().map(|s| (*s).to_string()));
            out.extend_from_slice(&argv[j + 1..]);
            return out;
        }
    }
    argv
}

fn run_cli(cli: Cli) -> Result<i32> {
    let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cwd = if let Some(dir) = cli.cwd {
        let abs = if dir.is_absolute() { dir } else { base.join(dir) };
        let canon = std::fs::canonicalize(&abs)
            .map_err(|e| anyhow::anyhow!("cannot change directory (-C) to '{}': {e}", abs.display()))?;
        if !canon.is_dir() {
            anyhow::bail!("-C path '{}' is not a directory", canon.display());
        }
        std::env::set_current_dir(&canon)
            .map_err(|e| anyhow::anyhow!("cannot enter directory (-C) '{}': {e}", canon.display()))?;
        canon
    } else { base };
    let resolve = match cli.cmd {
        Cmd::Daemon { sub: DaemonCmd::Status { .. } }
        | Cmd::Host { sub: HostCmd::Status }
        | Cmd::Sys { sub: SysCmd::Doctor } => CliCtx::explicit,
        _ => CliCtx::resolve_at,
    };
    let ctx = resolve(cli.home, cli.project, cli.line, cli.json, cwd)?;
    match cli.cmd {
        // =====================================================================
        // Primary v2.3 Surface
        // =====================================================================
        Cmd::New {
            src,
            name,
            from_git,
            full,
            remote_name,
            priority,
        } => cmd_surface::cmd_new(&ctx, src, name, from_git, full, remote_name, priority)?,
        Cmd::Fork(opts) => cmd_surface::cmd_fork(&ctx, opts)?,
        Cmd::Close { pod_id: Some(pid), socket, .. } => cmd_node::cmd_node_unmount(&ctx, socket, pid)?,
        Cmd::Close { name, force, reason, expect_tip, .. } => {
            let name = name.ok_or_else(|| anyhow::anyhow!("specify a workspace name: `layr close <name>`"))?;
            cmd_vcs::cmd_line_delete(&ctx, name, force, reason.as_deref(), expect_tip.as_deref())?;
        }
        Cmd::Snap(opts) => cmd_surface::cmd_snap(&ctx, opts)?,
        Cmd::Status { all_overlaps, paths } => cmd_vcs::cmd_status(&ctx, paths, all_overlaps)?,
        Cmd::Diff(opts) => {
            let body = opts.render(&ctx, false)?;
            print!("{body}");
        }
        Cmd::Log {
            revset,
            layer,
            limit,
            author,
            since,
            until,
            grep,
            pickaxe,
            path,
            oneline: _,
            mut paths,
        } => {
            if let Some(p) = path {
                paths.insert(0, p);
            }
            cmd_vcs::cmd_log(
                &ctx,
                revset,
                layer,
                limit,
                cmd_vcs::LogFilter {
                    author,
                    since,
                    until,
                    grep,
                    pickaxe,
                    paths,
                },
            )?
        }
        Cmd::Undo { checkpoints: true, .. } => cmd_vcs::cmd_checkpoint_list(&ctx)?,
        Cmd::Undo { log: true, limit, .. } => cmd_vcs::cmd_op_log(&ctx, limit)?,
        Cmd::Undo { checkpoint: Some(epoch), reason, .. } => {
            cmd_vcs::cmd_checkpoint_rollback(&ctx, Some(epoch), reason.as_deref())?;
        }
        Cmd::Undo { expected_op_id, reason, .. } => cmd_vcs::cmd_undo(&ctx, expected_op_id, reason.as_deref())?,
        Cmd::Run(opts) => return cmd_surface::cmd_run_unified(&ctx, opts),
        Cmd::Layer { sub } => match sub {
            LayerCmd::List => cmd_vcs::cmd_layer_list(&ctx)?,
            LayerCmd::Create {
                name,
                paths,
                remote,
                visibility,
                encrypted,
                from_git,
                max_cache_gb,
            } => cmd_vcs::cmd_layer_create(
                &ctx,
                name,
                paths,
                remote,
                visibility.or_else(|| encrypted.then(|| "private".to_string())),
                from_git,
                max_cache_gb,
            )?,
            LayerCmd::Grant { layer, peer_id } => cmd_vcs::cmd_layer_grant(&ctx, layer, peer_id)?,
            LayerCmd::Rotate { layer } => cmd_net::cmd_layer_rotate(&ctx, layer)?,
            LayerCmd::Pin { layer, path_glob } => cmd_vcs::cmd_layer_pin(&ctx, layer, path_glob)?,
            LayerCmd::Unpin { layer, path_glob } => {
                cmd_vcs::cmd_layer_unpin(&ctx, layer, path_glob)?
            }
            LayerCmd::Pins { layer } => cmd_vcs::cmd_layer_pins(&ctx, layer)?,
        },
        Cmd::Review {
            sub,
            change_id,
            verdict,
            body,
        } => match sub {
            Some(ReviewCmd::Open {
                rev,
                target,
                title,
                body,
                expect,
            }) => cmd_collab::cmd_change_open(&ctx, rev, target, title, body, expect)?,
            Some(ReviewCmd::List { status }) => cmd_collab::cmd_change_list(&ctx, status)?,
            Some(ReviewCmd::Show { id }) => cmd_collab::cmd_change_show(&ctx, id)?,
            Some(ReviewCmd::Close { id }) => cmd_collab::cmd_change_close(&ctx, id)?,
            Some(ReviewCmd::Approve { change_id, body }) => {
                cmd_collab::cmd_review(&ctx, change_id, "approve".into(), body)?
            }
            Some(ReviewCmd::RequestChanges { change_id, body }) => {
                cmd_collab::cmd_review(&ctx, change_id, "request-changes".into(), body)?
            }
            Some(ReviewCmd::Comment {
                target_id,
                target_kind,
                body,
            }) => cmd_collab::cmd_comment(&ctx, target_kind, target_id, body)?,
            Some(ReviewCmd::Attach {
                target_id,
                target_kind,
                file,
                caption,
            }) => cmd_collab::cmd_screenshot(&ctx, target_kind, target_id, file, caption)?,
            None => {
                let cid = change_id.ok_or_else(|| {
                    anyhow::anyhow!("specify a subcommand (`layr review open|ls|approve|comment|attach`)")
                })?;
                cmd_collab::cmd_review(&ctx, cid, verdict, body)?;
            }
        },
        Cmd::Land(opts) => return opts.run(&ctx),
        Cmd::Release {
            tag,
            rev,
            public_url,
            token_file,
            state,
            append,
            no_local,
            files,
        } => {
            if !no_local {
                cmd_collab::cmd_release(&ctx, tag.clone(), rev, files.clone())?;
            }
            if let Some(url) = public_url {
                cmd_release::cmd_release_publish(&ctx, tag, url, token_file, state, append, files)?;
            } else if no_local {
                anyhow::bail!("--no-local requires --public-url");
            }
        }
        Cmd::Pull {
            remote,
            caches,
            fetch_only,
        } => {
            if fetch_only {
                cmd_net::cmd_fetch(&ctx, remote, caches)?;
            } else {
                cmd_net::cmd_pull(&ctx, remote, caches)?;
            }
        }
        Cmd::Push {
            remote,
            layers,
            caches,
            tags,
            all,
            expect,
            branch,
            force,
            keep_cache_entries,
            from_dirs,
            oci,
        } => cmd_surface::cmd_push_unified(
            &ctx,
            remote,
            layers,
            caches,
            tags,
            all,
            expect,
            branch,
            force,
            keep_cache_entries,
            from_dirs,
            oci,
        )?,
        Cmd::Trust { sub } => match sub {
            TrustCmd::Id => cmd_net::cmd_peer_id(&ctx)?,
            TrustCmd::Invite {
                role,
                listen,
                layers,
                ttl,
                pair_project,
            } => cmd_net::cmd_trust_invite(&ctx, role, listen, layers, ttl, pair_project)?,
            TrustCmd::Pair {
                listen,
                layers,
                ttl,
                pair_project,
            } => cmd_net::cmd_peer_serve(
                &ctx,
                cmd_net::PeerServeOptions::for_pairing(listen, None, layers, ttl, pair_project),
            )?,
            TrustCmd::Join { addr, code, layers } => cmd_net::cmd_peer_join(&ctx, addr, code, layers)?,
            TrustCmd::Peers => cmd_net::cmd_peer_list(&ctx)?,
            TrustCmd::Grant { peer_id, caps } => cmd_net::cmd_peer_grant(&ctx, peer_id, caps)?,
            TrustCmd::Revoke {
                peer_id,
                caps,
                all,
                rotate_layers,
            } => cmd_net::cmd_trust_revoke(&ctx, peer_id, caps, all, rotate_layers)?,
            TrustCmd::Gate {
                ref_name,
                checks,
                require_review,
                clear,
            } => cmd_collab::cmd_protect(&ctx, ref_name, checks, require_review, clear)?,
            TrustCmd::Remote { sub } => match sub {
                RemoteCmd::Add {
                    name,
                    url,
                    priority,
                    layers,
                    caches,
                    sync,
                    local,
                } => cmd_net::cmd_remote_add(&ctx, name, url, priority, layers, caches, sync, local)?,
                RemoteCmd::List => cmd_net::cmd_remote_list(&ctx)?,
                RemoteCmd::Remove { name, local } => cmd_net::cmd_remote_remove(&ctx, name, local)?,
            },
        },
        Cmd::Mcp { sub } => match sub {
            McpCmd::Serve => mcp::cmd_mcp_serve(&ctx)?,
        },
        Cmd::Daemon { sub } => match sub {
            DaemonCmd::Start(opts) => cmd_surface::cmd_daemon_start(&ctx, opts)?,
            DaemonCmd::Stop => cmd_net::cmd_host_stop(&ctx)?,
            DaemonCmd::Restart => cmd_net::lifecycle::restart(&ctx)?,
            DaemonCmd::Status { role, socket } => {
                cmd_surface::cmd_daemon_status(&ctx, role, socket)?
            }
        },
        Cmd::Sys { sub } => match sub {
            SysCmd::Gc {
                stats,
                grace_secs,
                max_cache_gb,
            } => cmd_net::cmd_gc(&ctx, stats, grace_secs, max_cache_gb)?,
            SysCmd::Sweep { name, dry_run, grace_secs } => cmd_collab::cmd_cache_sweep(&ctx, name, dry_run, grace_secs)?,
            SysCmd::Stats => cmd_collab::cmd_cache_stats(&ctx)?,
            SysCmd::Doctor => cmd_net::cmd_doctor(&ctx)?,
            SysCmd::Config { sub } => match sub {
                ConfigCmd::Get { key } => cmd_vcs::cmd_config_get(&ctx, key)?,
                ConfigCmd::Set { key, value } => cmd_vcs::cmd_config_set(&ctx, key, value)?,
                ConfigCmd::List => cmd_vcs::cmd_config_list(&ctx)?,
            },
            SysCmd::Update {
                source,
                version,
                check,
                force,
                target,
            } => cmd_surface::cmd_sys_update(&ctx, source, version, check, force, target)?,
            SysCmd::Version => cmd_surface::print_version(),
            SysCmd::Watch { once, interval_ms } => cmd_vcs::cmd_watch(&ctx, once, interval_ms)?,
        },
        Cmd::Git { sub } => match sub {
            GitBridgeCmd::Fsmonitor { version, token } => cmd_vcs::cmd_fsmonitor(&ctx, version, token)?,
            GitBridgeCmd::RevParse { rev, layer, short } => cmd_vcs::cmd_rev_parse(&ctx, rev, layer, short)?,
            GitBridgeCmd::ImportV1(opts) => import_v1::cmd_migrate_v1(&ctx, opts)?,
            GitBridgeCmd::Show { rev, layer } => cmd_vcs::cmd_show(&ctx, rev, layer)?,
            GitBridgeCmd::Blame { path, rev, layer } => cmd_vcs::cmd_blame(&ctx, path, rev, layer)?,
            GitBridgeCmd::Ref { sub } => match sub {
                RefCmd::Set { name, rev, layer, immutable } => cmd_vcs::cmd_ref_set(&ctx, name, rev, layer, immutable)?,
                RefCmd::List { layer, prefix } => cmd_vcs::cmd_ref_list(&ctx, layer, prefix)?,
                RefCmd::Delete { name, layer } => cmd_vcs::cmd_ref_delete(&ctx, name, layer)?,
            },
            GitBridgeCmd::Tag { name, rev } => cmd_vcs::cmd_tag(&ctx, name, rev)?,
            GitBridgeCmd::Stash { sub } => match sub {
                StashCmd::Push { message } => cmd_vcs::cmd_stash_push(&ctx, message)?,
                StashCmd::Pop { stash_ref, stop } => cmd_vcs::cmd_stash_pop(&ctx, stash_ref, stop.choice())?,
                StashCmd::List => cmd_vcs::cmd_stash_list(&ctx)?,
            },
            GitBridgeCmd::Rebase { onto, stop } => cmd_vcs::cmd_rebase(&ctx, onto, stop.choice())?,
            GitBridgeCmd::CherryPick { rev, stop } => cmd_vcs::cmd_cherry_pick(&ctx, rev, stop.choice())?,
            GitBridgeCmd::Revert { rev, stop } => cmd_vcs::cmd_revert(&ctx, rev, stop.choice())?,
        },
        Cmd::Why {
            path,
            rev,
            lines,
            layer,
        } => cmd_vcs::cmd_why(&ctx, path, rev, lines, layer)?,

        // =====================================================================
        // Remaining Legacy v2 Subcommands
        // =====================================================================
        Cmd::Merge {
            rev,
            queue,
            target,
            title,
            expect,
        } => return cmd_vcs::cmd_merge(
            &ctx,
            Some(rev),
            queue,
            if queue { Some(target) } else { None },
            title,
            expect,
            cmd_vcs::LandExtra { allow_conflicts: true, ..Default::default() },
        ),
        Cmd::Line { sub } => match sub {
            LineCmd::New {
                name,
                from,
                attach,
                no_private,
                read_only,
                allow_write,
                deny_write,
            } => cmd_vcs::cmd_line_new(
                &ctx,
                name,
                from,
                attach,
                no_private,
                read_only,
                allow_write,
                deny_write,
                &[],
            )?,
            LineCmd::List => cmd_vcs::cmd_line_list(&ctx)?,
            LineCmd::Delete { name, force, expect_tip } => {
                cmd_vcs::cmd_line_delete(&ctx, name, force, None, expect_tip.as_deref())?
            }
            LineCmd::Fork { dst, from_line } => cmd_vcs::cmd_line_fork(&ctx, dst, from_line, &[])?,
        },
        Cmd::Checkpoint { sub } => match sub {
            CheckpointCmd::Save { message } => cmd_vcs::cmd_checkpoint_save(&ctx, message)?,
            CheckpointCmd::Rollback { epoch } => cmd_vcs::cmd_checkpoint_rollback(&ctx, epoch, None)?,
            CheckpointCmd::List => cmd_vcs::cmd_checkpoint_list(&ctx)?,
        },
        Cmd::Cache { sub } => match sub {
            CacheCmd::Save {
                name,
                sweep,
                workspace,
                erofs,
                erofs_only,
            } => cmd_collab::cmd_cache_save(&ctx, name, sweep, workspace, erofs, erofs_only)?,
            CacheCmd::SaveExt4 {
                name,
                image_path,
                workspace,
            } => cmd_node::cmd_cache_save_ext4(&ctx, name, image_path, workspace)?,
            CacheCmd::Warm { name } => cmd_collab::cmd_cache_warm(&ctx, name)?,
            CacheCmd::FetchWarm {
                name,
                remote,
                workspace,
                cache_path,
                adapter,
                no_fallback_latest,
            } => cmd_collab::cmd_cache_fetch_warm(
                &ctx,
                name,
                remote,
                workspace,
                cache_path,
                adapter,
                !no_fallback_latest,
            )?,
            CacheCmd::Stats => cmd_collab::cmd_cache_stats(&ctx)?,
            CacheCmd::Sweep { name, dry_run, grace_secs } => cmd_collab::cmd_cache_sweep(&ctx, name, dry_run, grace_secs)?,
            CacheCmd::Clean => cmd_collab::cmd_cache_clean(&ctx)?,
            CacheCmd::Gc { max_gb } => cmd_collab::cmd_cache_gc(&ctx, max_gb)?,
            CacheCmd::Cc { args } => return cmd_collab::cmd_cache_cc(&ctx, args),
            CacheCmd::Retest {
                test_name,
                inputs,
                command,
            } => return cmd_collab::cmd_cache_retest(&ctx, test_name, inputs, command),
        },
        Cmd::Bisect {
            good,
            bad,
            on_peer,
            command,
        } => cmd_collab::cmd_bisect(&ctx, good, bad, on_peer, command)?,
        Cmd::Queue { sub } => match sub {
            QueueCmd::Add { change_id, expect } => cmd_collab::cmd_queue_add(&ctx, change_id, expect)?,
            QueueCmd::List => cmd_collab::cmd_queue_list(&ctx)?,
            QueueCmd::Run {
                speculative,
                max_parallel,
                peers,
            } => cmd_collab::cmd_queue_run(&ctx, speculative, max_parallel, peers)?,
        },
        Cmd::Comment {
            target_id,
            target_kind,
            body,
        } => cmd_collab::cmd_comment(&ctx, target_kind, target_id, body)?,
        Cmd::Screenshot {
            target_id,
            target_kind,
            file,
            caption,
        } => cmd_collab::cmd_screenshot(&ctx, target_kind, target_id, file, caption)?,
        Cmd::Node { sub } => match sub {
            NodeCmd::Serve(n) => cmd_node::cmd_node_serve(
                &ctx,
                n.socket,
                n.data_root,
                n.mount_root,
                n.peer,
                n.s3,
                n.mem_cache_mb,
                n.uid,
                n.gid,
                n.metrics_listen,
                n.block_backend,
            )?,
            NodeCmd::Mount {
                socket,
                workspace,
                cache_name,
                target_path,
                pod_id,
                remote,
                s3,
                tree_id,
                from_state,
                extra_lower,
                mode,
                skip_git_mtime_sync,
            } => cmd_node::cmd_node_mount(
                &ctx,
                socket,
                workspace,
                cache_name,
                target_path,
                pod_id,
                remote,
                s3,
                tree_id,
                from_state,
                extra_lower,
                mode,
                skip_git_mtime_sync,
            )?,
            NodeCmd::Unmount { socket, pod_id } => cmd_node::cmd_node_unmount(&ctx, socket, pod_id)?,
            NodeCmd::Freeze {
                socket,
                pod_id,
                remote,
                push,
            } => cmd_node::cmd_node_freeze(&ctx, socket, pod_id, remote, push)?,
            NodeCmd::Status { socket } => cmd_node::cmd_node_status(&ctx, socket)?,
        },
        Cmd::Image { sub } => match sub {
            ImageCmd::Compose { layers, img } => cmd_node::cmd_image_compose(
                &ctx, layers, img.oci.arch, img.oci.os, img.oci.entrypoint, img.oci.cmd, img.oci.env,
                img.oci.workdir, img.oci.user, img.remote, img.s3, img.push_oci, img.oci.oci_token,
            )?,
        },
        Cmd::Snapshotter { sub } => match sub {
            SnapshotterCmd::Serve {
                socket,
                root,
                node_socket,
                peer,
            } => cmd_node::cmd_snapshotter_serve(socket, root, node_socket, peer)?,
        },
        Cmd::Memo { sub: MemoCmd::Run { name, options, remote, command } } => {
            return cmd_node::cmd_memo_run(&ctx, name, options, remote, layr_run::LeaseMode::Disabled, command);
        }
        Cmd::Debug { sub } => match sub {
            DebugCmd::Freeze {
                socket,
                pod_id,
                dir,
                workspace,
                command,
                exit_code,
                notes,
                remote,
            } => cmd_node::cmd_debug_freeze(
                &ctx, socket, pod_id, dir, workspace, command, exit_code, notes, remote,
            )?,
            DebugCmd::Restore {
                state_id,
                out,
                remote,
                socket,
                mount,
            } => cmd_node::cmd_debug_restore(&ctx, state_id, out, remote, socket, mount)?,
        },
        Cmd::Peer { sub } => match sub {
            PeerCmd::Id => cmd_net::cmd_peer_id(&ctx)?,
            PeerCmd::Serve(opts) => cmd_net::cmd_peer_serve(&ctx, opts)?,
            PeerCmd::Join { addr, code, layers } => cmd_net::cmd_peer_join(&ctx, addr, code, layers)?,
            PeerCmd::List => cmd_net::cmd_peer_list(&ctx)?,
            PeerCmd::Grant { peer_id, caps } => cmd_net::cmd_peer_grant(&ctx, peer_id, caps)?,
        },
        Cmd::Clone {
            source,
            project,
            lazy,
            remote_name,
            priority,
        } => cmd_net::cmd_clone(&ctx, source, project, lazy, remote_name, priority)?,
        Cmd::Host { sub } => match sub {
            HostCmd::Start {
                listen,
                autoupdate,
                autoupdate_interval_secs,
            } => cmd_net::cmd_host_start(&ctx, listen, autoupdate, autoupdate_interval_secs, None)?,
            HostCmd::Status => cmd_net::cmd_host_status(&ctx)?,
            HostCmd::Stop => cmd_net::cmd_host_stop(&ctx)?,
        },
    }
    Ok(0)
}

fn main() -> ExitCode {
    if let Some(code) = maybe_dispatch_layr_cc() {
        return code;
    }
    let argv = normalize_legacy_argv(env::args().collect());
    refuse_git_commit(&argv);
    let matches = Cli::command().get_matches_from(&argv);
    let matched_cmd = matches.subcommand_name().unwrap_or("").to_string();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let json_mode = cli.json;
    let cost_out = cli.cost_out.take();
    if cost_out.is_some() {
        layr_objects::cost::enable();
        layr_objects::cost::inc(layr_objects::cost::Cost::CliInvocations);
    }
    let res = run_cli(cli).and_then(|code| {
        if let Some(err) = OUTPUT_ERROR.get() && err.kind() != std::io::ErrorKind::BrokenPipe {
            anyhow::bail!("writing stdout: {err}");
        }
        Ok(code)
    });
    if let Some(ref path) = cost_out
        && let Err(e) = layr_objects::cost::write_report(path, &matched_cmd)
    {
        eprintln!("error: write --cost-out {}: {e:#}", path.display());
        return ExitCode::from(1);
    }
    match res {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(err) => {
            if json_mode {
                eprintln!(
                    "{}",
                    serde_json::json!({ "ok": false, "error": format!("{err:#}") })
                );
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::from(if err.downcast_ref::<layr_core::AmendRefused>().is_some() { 2 } else { 1 })
        }
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;
    use clap::CommandFactory;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use syn::visit::{self, Visit};
    use syn::{Expr, ExprArray, ExprCall, ExprLit, ExprMacro, ExprMethodCall, Lit};

    /// Exact leaf CLI commands intentionally excluded from local offline `tests/it/scenarios/`
    /// (interactive TTY, external cloud/SSH/daemon lifecycle, or self-updater).
    /// Checked bidirectionally with EXACT leaf equality (never prefixes) so any newly added
    /// command or newly covered command immediately fails CI.
    const UNCOVERED_ALLOWLIST: &[(&str, &str)] = &[
        ("daemon restart", "Daemon restart lifecycle covered via daemon_lifecycle.rs"),
        ("daemon start", "Daemon start lifecycle covered via daemon_lifecycle.rs"),
        ("daemon stop", "Daemon stop lifecycle covered via daemon_lifecycle.rs"),
        ("git fsmonitor", "Git fsmonitor v2 protocol helper invoked by git daemon"),
        ("git import-v1", "Legacy Layr v1 migration helper"),
        ("layer grant", "Multi-peer encrypted layer grant covered by layr-core/layr-net tests"),
        ("release", "Release/version bump workflow (covered by unit/release tests)"),
        ("sys config list", "Global config listing command"),
        ("sys sweep", "Duplicate umbrella alias of `cache sweep`"),
        ("sys update", "Self-updater fetches GitHub releases over the network"),
        ("sys watch", "Long-running file watcher daemon"),
        ("trust grant", "Multi-peer encrypted trust grant requires peer key exchange"),
        ("trust invite", "Multi-peer invite token requires peer key exchange"),
        ("trust join", "Multi-peer join requires peer key exchange"),
        ("trust pair", "Multi-peer pairing requires live peer exchange"),
        ("trust peers", "Peer listing requires paired peers"),
        ("trust revoke", "Multi-peer revocation requires peer key exchange"),
    ];

    fn manifest_dir() -> PathBuf {
        std::env::var_os("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
    }

    fn collect_visible_commands(cmd: &clap::Command, prefix: &[String], out: &mut BTreeSet<String>) {
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() || sub.get_name() == "help" {
                continue;
            }
            let mut path = prefix.to_vec();
            path.push(sub.get_name().to_string());
            let has_visible_children = sub
                .get_subcommands()
                .any(|c| !c.is_hide_set() && c.get_name() != "help");
            if has_visible_children {
                collect_visible_commands(sub, &path, out);
            } else {
                out.insert(path.join(" "));
            }
        }
    }

    struct CliInvocationCollector {
        /// Leading command paths extracted strictly from CLI invocation arg positions
        /// (after skipping leading global flags like `--home <v>`, `--json`, `-p <v>`, `-l <v>`).
        commands: BTreeSet<String>,
        /// Local variable names bound to a `layr` command in the current function scope.
        layr_vars: BTreeSet<String>,
    }

    impl CliInvocationCollector {
        fn receiver_is_layr_cmd(&self, expr: &Expr) -> bool {
            match expr {
                Expr::MethodCall(mc) => {
                    let m = mc.method.to_string();
                    if m == "layr" {
                        return true;
                    }
                    if m == "cmd" {
                        return false;
                    }
                    self.receiver_is_layr_cmd(&mc.receiver)
                }
                Expr::Call(call) => {
                    let is_cmd_new = matches!(&*call.func, Expr::Path(p) if p.path.segments.last().is_some_and(|s| s.ident == "new"));
                    if is_cmd_new && let Some(first) = call.args.first() {
                        return expr_mentions_layr_bin(first);
                    }
                    callee_name(&call.func)
                        .is_some_and(|n| matches!(n.as_str(), "layr_cmd" | "layr"))
                }
                Expr::Path(p) => p
                    .path
                    .get_ident()
                    .is_some_and(|id| self.layr_vars.contains(&id.to_string())),
                Expr::Reference(r) => self.receiver_is_layr_cmd(&r.expr),
                Expr::Paren(p) => self.receiver_is_layr_cmd(&p.expr),
                Expr::Group(g) => self.receiver_is_layr_cmd(&g.expr),
                _ => false,
            }
        }

        fn record_argv(&mut self, argv: &[Option<String>]) {
            // Walk leading tokens, skipping global flags that may precede the subcommand.
            let mut idx = 0usize;
            while idx < argv.len() {
                match argv[idx].as_deref() {
                    Some("--json") => idx += 1,
                    Some("--home" | "-p" | "--project" | "-l" | "--line" | "--cost-out" | "-C" | "--cwd") => {
                        idx += 2;
                    }
                    Some(s) if s.starts_with('-') => idx += 1,
                    _ => break,
                }
            }
            // Collect up to 3 consecutive non-flag literal tokens as candidate command path prefixes.
            let mut cmd_tokens: Vec<&str> = Vec::new();
            for item in &argv[idx..] {
                match item.as_deref() {
                    Some(s) if !s.is_empty() && !s.starts_with('-') => {
                        cmd_tokens.push(s);
                        if cmd_tokens.len() == 3 {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            for len in 1..=cmd_tokens.len() {
                self.commands.insert(cmd_tokens[..len].join(" "));
            }
        }

        fn inspect_args_expr(&mut self, expr: &Expr) {
            match expr {
                Expr::Reference(r) => self.inspect_args_expr(&r.expr),
                Expr::Group(g) => self.inspect_args_expr(&g.expr),
                Expr::Paren(p) => self.inspect_args_expr(&p.expr),
                Expr::Array(ExprArray { elems, .. }) => {
                    let argv: Vec<Option<String>> = elems.iter().map(lit_str).collect();
                    self.record_argv(&argv);
                }
                Expr::Macro(ExprMacro { mac, .. }) if mac.path.is_ident("vec") => {
                    use syn::parse::Parser;
                    let parser =
                        syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated;
                    if let Ok(elems) = parser.parse2(mac.tokens.clone()) {
                        let argv: Vec<Option<String>> = elems.iter().map(lit_str).collect();
                        self.record_argv(&argv);
                    }
                }
                Expr::MethodCall(mc) if mc.method == "concat" => {
                    // Handles `[&["fork", name, ...][..], opts].concat()`
                    if let Expr::Array(ExprArray { elems, .. }) = &*mc.receiver
                        && let Some(first) = elems.first()
                    {
                        self.inspect_args_expr(first);
                    }
                }
                Expr::Index(ix) => self.inspect_args_expr(&ix.expr),
                _ => {}
            }
        }
    }

    fn lit_str(expr: &Expr) -> Option<String> {
        match expr {
            Expr::Lit(ExprLit { lit: Lit::Str(s), .. }) => Some(s.value()),
            Expr::Reference(r) => lit_str(&r.expr),
            Expr::Group(g) => lit_str(&g.expr),
            _ => None,
        }
    }

    fn callee_name(func: &Expr) -> Option<String> {
        match func {
            Expr::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
            Expr::Paren(p) => callee_name(&p.expr),
            _ => None,
        }
    }

    fn pat_ident_name(pat: &syn::Pat) -> Option<String> {
        match pat {
            syn::Pat::Ident(pi) => Some(pi.ident.to_string()),
            syn::Pat::Type(pt) => pat_ident_name(&pt.pat),
            _ => None,
        }
    }

    fn expr_mentions_layr_bin(expr: &Expr) -> bool {
        match expr {
            Expr::Call(c) => callee_name(&c.func).is_some_and(|n| n == "layr_bin"),
            Expr::Macro(m) => {
                m.mac.path.is_ident("layr_bin")
                    || (m.mac.path.is_ident("env")
                        && m.mac.tokens.to_string().contains("CARGO_BIN_EXE_layr"))
            }
            Expr::Path(p) => p
                .path
                .segments
                .last()
                .is_some_and(|s| matches!(s.ident.to_string().as_str(), "layr" | "bin" | "layr_bin")),
            Expr::Reference(r) => expr_mentions_layr_bin(&r.expr),
            Expr::Paren(p) => expr_mentions_layr_bin(&p.expr),
            _ => false,
        }
    }

    impl<'ast> Visit<'ast> for CliInvocationCollector {
        fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
            let saved = std::mem::take(&mut self.layr_vars);
            visit::visit_item_fn(self, node);
            self.layr_vars = saved;
        }

        fn visit_local(&mut self, node: &'ast syn::Local) {
            if let Some(init) = &node.init
                && let Some(name) = pat_ident_name(&node.pat)
            {
                if self.receiver_is_layr_cmd(&init.expr) {
                    self.layr_vars.insert(name);
                } else {
                    self.layr_vars.remove(&name);
                }
            }
            visit::visit_local(self, node);
        }

        fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
            let m = node.method.to_string();
            if m == "layr" {
                // `sb.layr(bin, cwd, ["sub", ...])`
                if let Some(arg) = node.args.iter().nth(2) {
                    self.inspect_args_expr(arg);
                }
            } else if m == "args" && self.receiver_is_layr_cmd(&node.receiver) {
                // `Command::new(layr_bin()).args(["sub", ...])` or `sb.layr(...).args(...)`
                if let Some(arg) = node.args.first() {
                    self.inspect_args_expr(arg);
                }
            }
            visit::visit_expr_method_call(self, node);
        }

        fn visit_expr_call(&mut self, node: &'ast ExprCall) {
            if let Some(name) = callee_name(&node.func)
                && matches!(
                    name.as_str(),
                    "run_layr" | "run_layr_in" | "run" | "cli" | "layr" | "layr_json" | "layr_ok" | "layr_err"
                )
            {
                for arg in &node.args {
                    self.inspect_args_expr(arg);
                }
            }
            visit::visit_expr_call(self, node);
        }
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name().and_then(|n| n.to_str()) == Some("_template") {
                continue;
            }
            if p.is_dir() {
                collect_rs_files(&p, out);
            } else if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn every_public_cli_subcommand_is_covered_or_explicitly_allowlisted() {
        let cmd = Cli::command();
        let mut visible = BTreeSet::new();
        collect_visible_commands(&cmd, &[], &mut visible);
        assert!(!visible.is_empty(), "Cli::command() returned no visible subcommands");

        let scenarios_dir = manifest_dir().join("tests/it/scenarios");
        let mut files = Vec::new();
        collect_rs_files(&scenarios_dir, &mut files);
        let mut collector = CliInvocationCollector {
            commands: BTreeSet::new(),
            layr_vars: BTreeSet::new(),
        };
        for f in files {
            let src = fs::read_to_string(&f).unwrap();
            let parsed = syn::parse_file(&src)
                .unwrap_or_else(|e| panic!("syn parse {}: {e}", f.display()));
            collector.visit_file(&parsed);
        }

        let allowlist: BTreeSet<&str> = UNCOVERED_ALLOWLIST.iter().map(|&(k, _)| k).collect();

        let mut uncovered = Vec::new();
        for c in &visible {
            if !collector.commands.contains(c) && !allowlist.contains(c.as_str()) {
                uncovered.push(c.clone());
            }
        }
        assert!(
            uncovered.is_empty(),
            "Public CLI commands have no CLI-invocation coverage in tests/it/scenarios/ (add a test or exact leaf allowlist entry):\n  - {}",
            uncovered.join("\n  - ")
        );

        // Exact bidirectional allowlist hygiene: every entry must exist as a visible leaf
        // command AND must not already be covered by tests/it/scenarios/.
        let mut stale = Vec::new();
        for &(leaf, _) in UNCOVERED_ALLOWLIST {
            if !visible.contains(leaf) || collector.commands.contains(leaf) {
                stale.push(leaf);
            }
        }
        assert!(
            stale.is_empty(),
            "Stale or already-covered exact leaf entries in UNCOVERED_ALLOWLIST: {stale:?}"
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
}
