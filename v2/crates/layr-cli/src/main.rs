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
mod mcp;
mod sync_loop;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use context::CliCtx;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Args, Debug)]
struct ShowArgs {
    #[arg(default_value = "@")]
    rev: String,
    #[arg(long)]
    layer: Option<String>,
}

#[derive(Args, Debug)]
struct BlameArgs {
    path: String,
    #[arg(long)]
    rev: Option<String>,
    #[arg(long)]
    layer: Option<String>,
}

#[derive(Args, Debug)]
struct RevParseArgs {
    #[arg(default_value = "@")]
    rev: String,
    #[arg(long, default_value = "main")]
    layer: String,
    #[arg(long)]
    short: bool,
}

#[derive(Args, Debug)]
struct ImportV1Args {
    path: PathBuf,
    #[arg(long = "project-name")]
    project_name: Option<String>,
    #[arg(long, value_delimiter = ',')]
    lines: Vec<String>,
    #[arg(long)]
    all_lines: bool,
    #[arg(long, default_value_t = 50_000)]
    history_depth: usize,
    #[arg(long)]
    skip_caches: bool,
    #[arg(long)]
    skip_packs: bool,
    #[arg(long)]
    no_materialize: bool,
    #[arg(long)]
    verify: bool,
}

#[derive(Args, Debug)]
struct ProtectArgs {
    ref_name: Option<String>,
    #[arg(long = "require", value_delimiter = ',')]
    checks: Vec<String>,
    #[arg(long)]
    require_review: bool,
    /// Clear required checks and review gate on `<ref_name>`
    #[arg(long)]
    clear: bool,
}

#[derive(Args, Debug)]
struct UpdateArgs {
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
}

#[derive(Args, Debug)]
struct GcArgs {
    #[arg(long)]
    stats: bool,
    #[arg(long, default_value_t = 3600)]
    grace_secs: u64,
    #[arg(long)]
    max_cache_gb: Option<u64>,
}

#[derive(Args, Debug)]
struct WatchArgs {
    #[arg(long)]
    once: bool,
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,
}

#[derive(Args, Debug)]
struct ImageSpecArgs {
    #[arg(long, hide_short_help = true)]
    remote: Option<String>,
    #[arg(long, hide_short_help = true)]
    s3: Option<String>,
    /// Publish composed EROFS image directly as a 2 KiB OCI v1.1 manifest
    #[arg(long, hide_short_help = true)]
    push_oci: Option<String>,
    #[arg(long, hide_short_help = true)]
    oci_token: Option<String>,
    #[arg(long, default_value = "arm64", hide_short_help = true)]
    arch: String,
    #[arg(long, default_value = "linux", hide_short_help = true)]
    os: String,
    #[arg(long = "entrypoint", hide_short_help = true)]
    entrypoint: Vec<String>,
    #[arg(long = "cmd", hide_short_help = true)]
    cmd: Vec<String>,
    #[arg(long = "env", hide_short_help = true)]
    env: Vec<String>,
    #[arg(long, default_value = "/", hide_short_help = true)]
    workdir: String,
    #[arg(long, default_value = "0:0", hide_short_help = true)]
    user: String,
}

#[derive(Parser, Debug)]
#[command(
    name = "layr",
    version,
    about = "Layr — Unified copy-on-write state system for code, stacked layers, build caches, databases, and crash snapshots"
)]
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

    /// JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    // =========================================================================
    // 1. State & Workspaces (primary v2.3 surface)
    // =========================================================================
    /// Create a new project or lazily open a remote (`peer://`, `git://`, `s3://`)
    New {
        /// Optional project name, local Git path, or remote URL/alias
        src: Option<String>,
        /// Optional project name when opening from a remote or Git repo
        name: Option<String>,
        /// Import an existing local Git repository
        #[arg(long)]
        from_git: Option<PathBuf>,
        /// Download all blobs eagerly instead of lazy zero-blob streaming
        #[arg(long)]
        full: bool,
        /// Remote alias to save when opening a URL (default: `origin`)
        #[arg(long, default_value = "origin")]
        remote_name: String,
        /// Read-through cascade priority (lower = tried first; default 10 for LAN)
        #[arg(long, default_value_t = 10)]
        priority: u32,
    },
    /// Open an instant CoW workspace (code + layers + warm caches, or `crash:<id>`)
    Fork {
        /// Workspace name (or output dir for `--from crash:<id>`). Omit to list workspaces.
        name: Option<String>,
        /// Starting revision, branch, state_id, or `crash:<state_id>`
        #[arg(long)]
        from: Option<String>,
        /// Fork dirty working copy state from another local workspace
        #[arg(long)]
        from_line: Option<String>,
        /// Attach an existing directory instead of creating under `<home>/projects/.../lines`
        #[arg(long)]
        attach: Option<PathBuf>,
        /// Warm named build caches into this workspace (comma-separated, e.g. `target,pgdata` or `all`)
        #[arg(long, value_delimiter = ',')]
        mount: Vec<String>,
        /// Omit private/encrypted layers from this workspace (agent isolation)
        #[arg(long)]
        no_private: bool,
        /// Mount this workspace read-only (VFS returns EROFS on any write)
        #[arg(long)]
        read_only: bool,
        /// Comma-separated glob allowlist for writes inside this workspace
        #[arg(long = "allow-write", value_delimiter = ',')]
        allow_write: Vec<String>,
        /// Comma-separated glob denylist for writes inside this workspace
        #[arg(long = "deny-write", value_delimiter = ',')]
        deny_write: Vec<String>,
        /// List all local workspaces
        #[arg(long, alias = "ls")]
        list: bool,
        /// Remote peer URL/alias when restoring `crash:<id>` or mounting on a cluster node
        #[arg(long, hide_short_help = true)]
        remote: Option<String>,
        /// Cluster node daemon Unix socket path
        #[arg(long, default_value = "/run/layr/api.sock", hide_short_help = true)]
        socket: PathBuf,
        /// Mount into a cluster pod via `layr daemon --role node`
        #[arg(long, hide_short_help = true)]
        pod_id: Option<String>,
        #[arg(long, default_value = "target-erofs", hide_short_help = true)]
        cache_name: String,
        #[arg(long, default_value = "target", hide_short_help = true)]
        target_path: String,
        #[arg(long, hide_short_help = true)]
        workspace: Option<PathBuf>,
        #[arg(long, hide_short_help = true)]
        s3: Option<String>,
        #[arg(long, hide_short_help = true)]
        tree_id: Option<String>,
        /// Frozen PR state_id to stack as top read-only overlay lowerdir (cross-pod build-once)
        #[arg(long = "from-state", hide_short_help = true)]
        from_state: Option<String>,
        #[arg(long = "extra-lower", hide_short_help = true)]
        extra_lower: Vec<String>,
        #[arg(long, default_value = "erofs-overlay", hide_short_help = true)]
        mode: String,
        #[arg(long, hide_short_help = true)]
        skip_git_mtime_sync: bool,
        /// Mount restored crash snapshot via node daemon instead of extracting files
        #[arg(long, hide_short_help = true)]
        mount_crash: bool,
    },
    /// Close and remove a local workspace
    Close {
        /// Workspace name to close
        name: Option<String>,
        /// Force close even with uncommitted changes
        #[arg(long)]
        force: bool,
        /// Optional reason why this workspace/approach is being abandoned (recorded as a rejected note for `layr why`)
        #[arg(long)]
        reason: Option<String>,
        /// Unmount a cluster pod mount instead of deleting a local workspace
        #[arg(long, hide_short_help = true)]
        pod_id: Option<String>,
        #[arg(long, default_value = "/run/layr/api.sock", hide_short_help = true)]
        socket: PathBuf,
    },
    /// Snapshot code (advances HEAD), save a lightweight working-copy checkpoint (omit message), or snapshot `--artifact`
    Snap {
        /// Snapshot message for a code snapshot (or omit for a working-copy checkpoint)
        message: Option<String>,
        /// Snapshot message (alternative to positional message)
        #[arg(short = 'm', long = "message")]
        message_flag: Option<String>,
        /// Target layer for code snapshot (`main`, `internal`, `private`, ...)
        #[arg(long)]
        layer: Option<String>,
        /// Amend the previous commit on the current workspace
        #[arg(long)]
        amend: bool,
        /// Allow committing changes spanning multiple layers in one command
        #[arg(long)]
        allow_mixed: bool,
        /// Save a lightweight working-copy checkpoint without advancing HEAD (~1ms on LayrFS VFS; reflink dirty files natively)
        #[arg(long)]
        checkpoint: bool,
        /// Snapshot a binary artifact (`target`, `pgdata`, `./rootfs`, or crash dir) WITHOUT advancing HEAD
        #[arg(long)]
        artifact: Option<String>,
        /// Artifact format when `--artifact` is set: `tree`, `erofs`, `ext4`/`block-cow`, or `crash`
        #[arg(long, default_value = "tree", hide_short_help = true)]
        format: String,
        /// Sweep stale adapter artifacts before snapshotting a build cache
        #[arg(long, hide_short_help = true)]
        sweep: bool,
        /// Workspace directory for `--artifact` snapshots
        #[arg(long, hide_short_help = true)]
        workspace: Option<PathBuf>,
        /// Raw ext4 image path for `--format ext4` / `block-cow`
        #[arg(long, hide_short_help = true)]
        image_path: Option<PathBuf>,
        /// Pod ID when freezing a pod crash snapshot (`--format crash`)
        #[arg(long, hide_short_help = true)]
        pod_id: Option<String>,
        #[arg(long, default_value = "/run/layr/api.sock", hide_short_help = true)]
        socket: PathBuf,
        #[command(flatten)]
        img: ImageSpecArgs,
        #[arg(long, hide_short_help = true)]
        notes: Option<String>,
        /// Optional path filters for a code snapshot
        paths: Vec<String>,
    },
    /// Show working copy status, stacked layers, and live overlap radar (pass `<path>` to check sibling overlap before editing)
    Status {
        /// Optional repository-relative path to check which other active lines are modifying it
        path: Option<String>,
    },
    /// Show unified diff of working copy or between two revisions (supports `--path` or `-- <paths>`)
    Diff {
        rev1: Option<String>,
        rev2: Option<String>,
        #[arg(long)]
        layer: Option<String>,
        /// Filter diff to a repo-relative file or folder prefix
        #[arg(long = "path", alias = "dir")]
        path: Option<String>,
        /// Optional path filters after `--` (e.g. `layr diff @~2 @ -- src/lib.rs`)
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Show commit history (supports revsets `main..@`, `author(x)`, `grep(x)`, `file(p)`, and `--author`/`--since`/`--until`/`--grep`/`--path`)
    Log {
        revset: Option<String>,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        /// Filter by author name or email substring
        #[arg(long)]
        author: Option<String>,
        /// Filter commits on/after date (`YYYY-MM-DD`, RFC3339, unix seconds, or `24h`/`7d`)
        #[arg(long)]
        since: Option<String>,
        /// Filter commits on/before date (`YYYY-MM-DD`, RFC3339, unix seconds, or `24h`/`7d`)
        #[arg(long)]
        until: Option<String>,
        /// Filter commits whose message contains this substring
        #[arg(long)]
        grep: Option<String>,
        /// Filter commits touching a file or folder prefix
        #[arg(long = "path", alias = "dir")]
        path: Option<String>,
        /// Optional path filters after `--` (e.g. `layr log -n 10 -- src/`)
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Atomically undo the last operation (`--log` for op-log, `--checkpoint <epoch>` to rollback)
    Undo {
        /// Show the operation log instead of undoing
        #[arg(long)]
        log: bool,
        /// Number of op-log entries to show with `--log`
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Roll back to a working-copy checkpoint epoch instead of undoing an op-log entry
        #[arg(long)]
        checkpoint: Option<u32>,
        /// List saved working-copy checkpoints
        #[arg(long)]
        checkpoints: bool,
        /// Optional reason why this change/attempt is being undone (recorded as a rejected note for `layr why`)
        #[arg(long)]
        reason: Option<String>,
        /// Assert that the latest op_log entry matches this op_id before undoing (prevents undoing a sibling workspace's op)
        #[arg(long = "op")]
        expected_op_id: Option<String>,
    },

    // =========================================================================
    // 2. Compute
    // =========================================================================
    /// Run checks or commands (`--check`, `--memo`, `--on <peer>`, `--freeze-on-fail`, `--bisect`, `--sandbox`)
    Run {
        /// Target revision or `check:<name>` shorthand (default: `@`)
        #[arg(default_value = "@")]
        rev: String,
        /// Run a named check declared in `layr.toml`
        #[arg(long)]
        check: Option<String>,
        /// Run with sound VFS read/`ENOENT` tracing and Ed25519 memoization under this cache name
        #[arg(long)]
        memo: Option<String>,
        /// Binary-search for a regression across `<good>..<bad>` commits
        #[arg(long)]
        bisect: Option<String>,
        /// Execute on a paired LAN peer
        #[arg(long = "on")]
        on_peer: Option<String>,
        /// Freeze failing workspace state into a signed `crash:<state_id>` snapshot on non-zero exit
        #[arg(long)]
        freeze_on_fail: bool,
        #[arg(long)]
        save_caches: bool,
        #[arg(long)]
        keep: bool,
        /// Enforce OS-level process sandbox (macOS Seatbelt / Linux Landlock LSM)
        #[arg(long)]
        sandbox: bool,
        /// Hide private/encrypted layers from the workspace
        #[arg(long)]
        no_private: bool,
        /// Block network access inside `--sandbox`
        #[arg(long)]
        no_net: bool,
        /// Acquire an exclusive machine lease (waits for active runs and blocks new shared runs in FIFO order)
        #[arg(long)]
        exclusive: bool,
        /// Shared machine lease slot capacity (overrides `LAYR_RUN_SLOTS`; default 1)
        #[arg(long)]
        slots: Option<usize>,
        /// Bypass the machine lease scheduler
        #[arg(long)]
        no_lease: bool,
        /// Workspace root for `--memo` / `--freeze-on-fail`
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long = "env-key")]
        env_keys: Vec<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        #[arg(long = "input")]
        extra_inputs: Vec<String>,
        #[arg(long)]
        cache_failures: bool,
        #[arg(long)]
        no_cache: bool,
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(last = true)]
        command: Vec<String>,
    },

    // =========================================================================
    // 3. Stacked Layers (first-class concept)
    // =========================================================================
    /// Manage stacked public, Git-backed access, and E2EE private layers
    Layer {
        #[command(subcommand)]
        sub: LayerCmd,
    },

    // =========================================================================
    // 4. Delivery, Review & Releases
    // =========================================================================
    /// Reviewable changes: `open`, `ls`, `show`, `close`, `approve`, `request-changes`, `comment`, `attach`
    #[command(args_conflicts_with_subcommands = true)]
    Review {
        #[command(subcommand)]
        sub: Option<ReviewCmd>,
        /// Legacy positional change ID (`layr review <id> --verdict approve`)
        #[arg(hide = true)]
        change_id: Option<String>,
        #[arg(long, default_value = "approve", hide = true)]
        verdict: String,
        #[arg(long, default_value = "", hide = true)]
        body: String,
    },
    /// Land current line into `main`, or merge `<rev>` into the current line (override with `--target`)
    Land {
        /// Revision or workspace to land (omit to land `@` into `main`; pass `<rev>` to merge into current line)
        rev: Option<String>,
        /// Explicit target branch/line (e.g. `main`, `refs/heads/main`, or an integration line)
        #[arg(long)]
        target: Option<String>,
        /// Expected current target OID (atomic CAS; refuses land if target head moved)
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
        /// Submit into the automated merge queue instead of merging immediately
        #[arg(long)]
        queue: bool,
        /// Change title when submitting via `--queue`
        #[arg(long)]
        title: Option<String>,
        /// Speculatively test cumulative queue waves in parallel and land longest green prefix
        #[arg(long, hide_short_help = true)]
        speculative: bool,
        /// Max concurrent speculative waves (default 4)
        #[arg(long, default_value_t = 4, hide_short_help = true)]
        max_parallel: usize,
        /// LAN peers to distribute speculative check runs across
        #[arg(long = "peers", value_delimiter = ',', hide_short_help = true)]
        peers: Vec<String>,
        /// Drain queued changes now
        #[arg(long)]
        drain: bool,
        /// List pending changes in the merge queue
        #[arg(long = "list-queue", alias = "ls")]
        list_queue: bool,
    },
    /// Attach signed release artifacts to a tag, or publish directly to Layr Cloud (`--public-url`)
    Release {
        tag: String,
        #[arg(long)]
        rev: Option<String>,
        /// Publish plaintext public release files directly to Layr Cloud (e.g. https://cloud.layr.ws/p/layr)
        #[arg(long)]
        public_url: Option<String>,
        /// Bearer write token file (defaults to $LAYR_GATEWAY_TOKEN_FILE / $LAYR_GATEWAY_TOKEN)
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Optional commit OID to record in public files.json
        #[arg(long)]
        state: Option<String>,
        /// Merge uploaded files into an existing public release's files.json (additive two-phase publish)
        #[arg(long)]
        append: bool,
        /// Skip local repository attachment (for direct public release publishing)
        #[arg(long)]
        no_local: bool,
        files: Vec<PathBuf>,
    },

    // =========================================================================
    // 5. Network (strict directional boundary: pull in / push out)
    // =========================================================================
    /// Read-only sync inward from a remote (`peer://`, `s3://`, `git://`); never writes outward
    Pull {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
        /// Fetch objects and refs without advancing the active workspace head
        #[arg(long)]
        fetch_only: bool,
    },
    /// Explicit publish outward (`git://` zero-leak + `--expect`, `peer://`, `s3://`, `oci://`)
    Push {
        remote: Option<String>,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long)]
        caches: bool,
        /// Push only tags (`refs/tags/*`) without advancing branches on Git remotes
        #[arg(long)]
        tags: bool,
        /// Push to every configured remote (`cloud`, `github`, etc.)
        #[arg(long)]
        all: bool,
        /// Expected remote `refs/heads/main` OID (enforces server-side lease + readback on Git)
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
        /// Git remotes only: push the current line's head to `refs/heads/<BRANCH>` (for a pull request).
        /// Never moves `main`. Updates the branch only by fast-forward unless `--force`.
        #[arg(long)]
        branch: Option<String>,
        /// With `--branch`: allow a non-fast-forward update of that branch (lease on its current OID).
        #[arg(long, requires = "branch")]
        force: bool,
        /// Trim remote cache metadata (S3 meta.json) to newest N entries per (cache, os, arch, toolchain)
        #[arg(long)]
        keep_cache_entries: Option<usize>,
        /// Rootfs directories or tar layers when pushing an `oci://` image
        #[arg(long = "from")]
        from_dirs: Vec<PathBuf>,
        #[arg(long)]
        oci_token: Option<String>,
        #[arg(long, default_value = "arm64")]
        arch: String,
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long = "entrypoint")]
        entrypoint: Vec<String>,
        #[arg(long = "cmd")]
        cmd: Vec<String>,
        #[arg(long = "env")]
        env: Vec<String>,
        #[arg(long, default_value = "/")]
        workdir: String,
        #[arg(long, default_value = "0:0")]
        user: String,
    },

    // =========================================================================
    // 6. Trust, Unified Daemon, Maintenance & Git Plumbing
    // =========================================================================
    /// Security & mesh topology: `id`, `invite`, `pair`, `join`, `peers`, `grant`, `revoke`, `gate`, `remote`
    Trust {
        #[command(subcommand)]
        sub: TrustCmd,
    },
    /// Unified background daemon: `start --role local|peer|node`, `stop`, `status`
    Daemon {
        #[command(subcommand)]
        sub: DaemonCmd,
    },
    /// Maintenance & diagnostics: `gc`, `sweep`, `stats`, `doctor`, `config`, `update`, `version`, `watch`
    Sys {
        #[command(subcommand)]
        sub: SysCmd,
    },
    /// Git compatibility bridge & plumbing (`fsmonitor`, `rev-parse`, `import-v1`, `show`, `blame`, `ref`, `tag`, `stash`, `rebase`, `cherry-pick`, `revert`)
    Git {
        #[command(subcommand)]
        sub: GitBridgeCmd,
    },
    /// Native Model Context Protocol (`MCP`) stdio server for AI coding agents (`layr mcp serve`)
    Mcp {
        #[command(subcommand)]
        sub: McpCmd,
    },
    /// Explain who changed lines of a file, under which change/review, and with what check evidence
    Why {
        /// Repository-relative path to explain
        path: String,
        /// Target revision to inspect (default: `@`)
        #[arg(long, default_value = "@")]
        rev: String,
        /// Optional 1-based inclusive line range (`A,B`, `A-B`, or single line `A`)
        #[arg(short = 'L', long = "lines")]
        lines: Option<String>,
        /// Optional explicit layer name
        #[arg(long)]
        layer: Option<String>,
    },

    // =========================================================================
    // Hidden Legacy v2 Aliases (100% backwards-compatible, hidden from `--help`)
    // =========================================================================
    #[command(hide = true)]
    Init {
        name: Option<String>,
        #[arg(long)]
        from_git: Option<PathBuf>,
    },
    #[command(hide = true)]
    Commit {
        #[arg(short = 'm', long)]
        message: String,
        #[arg(long)]
        layer: Option<String>,
        #[arg(long)]
        amend: bool,
        #[arg(long)]
        allow_mixed: bool,
        paths: Vec<String>,
    },
    #[command(hide = true)]
    Show(ShowArgs),
    #[command(hide = true)]
    Blame(BlameArgs),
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
    Rebase { onto: String },
    #[command(hide = true)]
    Stash {
        #[command(subcommand)]
        sub: StashCmd,
    },
    #[command(hide = true)]
    CherryPick { rev: String },
    #[command(hide = true)]
    Revert { rev: String },
    #[command(hide = true)]
    Op {
        #[command(subcommand)]
        sub: OpCmd,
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
    Ref {
        #[command(subcommand)]
        sub: RefCmd,
    },
    #[command(hide = true)]
    Tag {
        name: Option<String>,
        rev: Option<String>,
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
    Change {
        #[command(subcommand)]
        sub: ChangeCmd,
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
    #[command(hide = true, alias = "self-update", alias = "upgrade")]
    Update(UpdateArgs),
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
    Protect(ProtectArgs),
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
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
    #[command(hide = true)]
    Fetch {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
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
    Watch(WatchArgs),
    #[command(hide = true)]
    Version,
    #[command(hide = true)]
    Fsmonitor { version: u32, token: String },
    #[command(hide = true)]
    Host {
        #[command(subcommand)]
        sub: HostCmd,
    },
    #[command(hide = true)]
    Doctor,
    #[command(hide = true)]
    Gc(GcArgs),
    #[command(hide = true)]
    RevParse(RevParseArgs),
    #[command(hide = true)]
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    #[command(hide = true, alias = "import-v1")]
    MigrateV1(ImportV1Args),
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
    /// Inspect or configure branch protection gates (omit flags to inspect; pass `--require` / `--require-review` / `--clear` to update)
    Gate(ProtectArgs),
    /// Manage remotes and their layer/cache sync policies
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
}

#[derive(Subcommand, Debug)]
enum DaemonCmd {
    /// Start the unified Layr daemon (`--role local | peer | node`)
    Start {
        /// Daemon role: `local` (VFS + PeerServer + cc.sock), `peer` (PeerServer + GC + cc.sock), or `node` (EKS CoW mounts + optional containerd snapshotter)
        #[arg(long, default_value = "local")]
        role: String,
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        /// Periodically check Layr Cloud for new releases and self-update (`local` role)
        #[arg(long)]
        autoupdate: bool,
        #[arg(long, default_value_t = 86400)]
        autoupdate_interval_secs: u64,
        /// Enable one-time pairing code (`peer` role)
        #[arg(long)]
        pair: bool,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        ttl: u64,
        #[arg(long)]
        pair_project: Option<String>,
        #[arg(long, default_value_t = 0)]
        keep_cache_entries: usize,
        #[arg(long, default_value_t = 0)]
        gc_interval_secs: u64,
        #[arg(long, default_value_t = 600)]
        gc_grace_secs: u64,
        #[arg(long)]
        prewarm_pool: bool,
        /// Node daemon CoW Unix socket (`node` role)
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr")]
        data_root: PathBuf,
        #[arg(long, default_value = "/run/layr/mounts")]
        mount_root: PathBuf,
        #[arg(long)]
        peer: Option<String>,
        #[arg(long)]
        s3: Option<String>,
        #[arg(long, default_value_t = 512)]
        mem_cache_mb: usize,
        #[arg(long, default_value_t = 1001)]
        uid: u16,
        #[arg(long, default_value_t = 1001)]
        gid: u16,
        /// Optional TCP address to expose read-only Prometheus `/metrics` and `/health` (`node` role, e.g. `0.0.0.0:9108`)
        #[arg(long)]
        metrics_listen: Option<String>,
        /// Block device backend for EROFS/ext4 mounts (`node` role): `auto` (ublk if available else nbd), `ublk`, or `nbd`
        #[arg(long, default_value = "auto")]
        block_backend: String,
        /// Also serve the `containerd` v2 proxy snapshotter alongside the node daemon (`node` role)
        #[arg(long)]
        snapshotter: bool,
        #[arg(long, default_value = "/run/layr/snapshotter.sock")]
        snapshotter_socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr-snapshotter")]
        snapshotter_root: PathBuf,
    },
    /// Stop the running local daemon
    Stop,
    /// Show daemon health, active mounts, and node NVMe pool stats
    Status {
        /// Optional daemon role filter (`local` or `node`); omit to check both
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum SysCmd {
    /// Cross-project mark-and-sweep GC and cache LRU eviction
    Gc(GcArgs),
    /// Sweep stale build-cache artifacts in the active workspace
    Sweep { name: Option<String> },
    /// Show build-cache and `layr-cc` action-cache statistics
    Stats,
    /// Diagnose Layr storage, identity, Git interop, and VFS backend
    Doctor,
    /// Inspect or update project `layr.toml` checks and settings, and the commit author (`user.name`, `user.email`)
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    /// Self-update `layr` from Layr Cloud with SHA-256 verification
    Update(UpdateArgs),
    /// Print layr version and build identity
    Version,
    /// Watch live file overlaps across all local workspaces
    Watch(WatchArgs),
}

#[derive(Subcommand, Debug)]
enum GitBridgeCmd {
    /// Git `core.fsmonitor` v2 hook
    Fsmonitor { version: u32, token: String },
    /// Resolve a revset (`@`, `main`, OID prefix) to its canonical Git commit OID
    RevParse(RevParseArgs),
    /// Migrate a Layr v1 store (`LAYR_ROOT`) or Git repo into Layr v2
    #[command(alias = "migrate-v1")]
    ImportV1(ImportV1Args),
    /// Show commit details, files, signed attachments, or exact file bytes (`<rev>:<path>`)
    Show(ShowArgs),
    /// Line-by-line commit attribution (optionally at an exact `--rev`)
    Blame(BlameArgs),
    /// Manage Git-compatible refs (`refs/heads/*`, `refs/tags/*`, `refs/stash/*`)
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
    Rebase { onto: String },
    /// Apply a single commit onto the current workspace
    CherryPick { rev: String },
    /// Create a reverse commit undoing a revision
    Revert { rev: String },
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
    },
    List,
}

#[derive(Subcommand, Debug)]
enum OpCmd {
    Log {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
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
        /// Import an existing local Git repository into a `visibility = "git"` layer
        #[arg(long)]
        from_git: Option<PathBuf>,
        /// Optional local cache limit in GiB for `visibility = "asset"` layers
        #[arg(long)]
        max_cache_gb: Option<u64>,
    },
    /// Grant a peer access to a layer (`layer:<name>`)
    Grant { layer: String, peer_id: String },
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
    Sweep { name: Option<String> },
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
enum ChangeCmd {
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
    List {
        #[arg(long)]
        status: Option<String>,
    },
    Show { id: String },
    Close { id: String },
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
    Serve {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr")]
        data_root: PathBuf,
        #[arg(long, default_value = "/run/layr/mounts")]
        mount_root: PathBuf,
        #[arg(long)]
        peer: Option<String>,
        #[arg(long)]
        s3: Option<String>,
        #[arg(long, default_value_t = 512)]
        mem_cache_mb: usize,
        #[arg(long, default_value_t = 1001)]
        uid: u16,
        #[arg(long, default_value_t = 1001)]
        gid: u16,
        #[arg(long)]
        metrics_listen: Option<String>,
        #[arg(long, default_value = "auto")]
        block_backend: String,
    },
    Mount {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value = "target-erofs")]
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
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
    },
    Freeze {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        push: bool,
    },
    Status {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum ImageCmd {
    Compose {
        #[arg(long = "layer", required = true)]
        layers: Vec<PathBuf>,
        #[command(flatten)]
        img: ImageSpecArgs,
    },
}

#[derive(Subcommand, Debug)]
enum SnapshotterCmd {
    Serve {
        #[arg(long, default_value = "/run/layr/snapshotter.sock")]
        socket: PathBuf,
        #[arg(long, default_value = "/mnt/k8s-disks/0/layr-snapshotter")]
        root: PathBuf,
        #[arg(long, default_value = "/run/layr/api.sock")]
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
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long = "env-key")]
        env_keys: Vec<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
        #[arg(long = "input")]
        extra_inputs: Vec<String>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        cache_failures: bool,
        #[arg(long)]
        no_cache: bool,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum DebugCmd {
    Freeze {
        #[arg(long, default_value = "/run/layr/api.sock")]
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
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long)]
        mount: bool,
    },
}

#[derive(Subcommand, Debug)]
enum PeerCmd {
    Id,
    Serve {
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        #[arg(long)]
        pair: bool,
        #[arg(long = "layer", value_delimiter = ',')]
        layers: Vec<String>,
        #[arg(long, default_value_t = 600)]
        ttl: u64,
        #[arg(long)]
        pair_project: Option<String>,
        #[arg(long, default_value_t = 0)]
        keep_cache_entries: usize,
        #[arg(long, default_value_t = 0)]
        gc_interval_secs: u64,
        #[arg(long, default_value_t = 600)]
        gc_grace_secs: u64,
        #[arg(long)]
        prewarm_pool: bool,
    },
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

    // Fast path: resolve `(home, project)` without opening SQLite when `LAYR_PROJECT` is set,
    // and dispatch to the local `layr` daemon over Unix Domain Socket (`cc.sock`) if running.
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

fn dispatch_remote_cmd(ctx: &CliCtx, sub: RemoteCmd) -> Result<()> {
    match sub {
        RemoteCmd::Add {
            name,
            url,
            priority,
            layers,
            caches,
            sync,
            local,
        } => cmd_net::cmd_remote_add(ctx, name, url, priority, layers, caches, sync, local),
        RemoteCmd::List => cmd_net::cmd_remote_list(ctx),
        RemoteCmd::Remove { name, local } => cmd_net::cmd_remote_remove(ctx, name, local),
    }
}

fn dispatch_ref_cmd(ctx: &CliCtx, sub: RefCmd) -> Result<()> {
    match sub {
        RefCmd::Set { name, rev, layer, immutable } => cmd_vcs::cmd_ref_set(ctx, name, rev, layer, immutable),
        RefCmd::List { layer, prefix } => cmd_vcs::cmd_ref_list(ctx, layer, prefix),
        RefCmd::Delete { name, layer } => cmd_vcs::cmd_ref_delete(ctx, name, layer),
    }
}

fn dispatch_stash_cmd(ctx: &CliCtx, sub: StashCmd) -> Result<()> {
    match sub {
        StashCmd::Push { message } => cmd_vcs::cmd_stash_push(ctx, message),
        StashCmd::Pop { stash_ref } => cmd_vcs::cmd_stash_pop(ctx, stash_ref),
        StashCmd::List => cmd_vcs::cmd_stash_list(ctx),
    }
}

fn dispatch_config_cmd(ctx: &CliCtx, sub: ConfigCmd) -> Result<()> {
    match sub {
        ConfigCmd::Get { key } => cmd_vcs::cmd_config_get(ctx, key),
        ConfigCmd::Set { key, value } => cmd_vcs::cmd_config_set(ctx, key, value),
        ConfigCmd::List => cmd_vcs::cmd_config_list(ctx),
    }
}

fn dispatch_import_v1(ctx: &CliCtx, a: ImportV1Args) -> Result<()> {
    import_v1::cmd_migrate_v1(
        ctx,
        import_v1::MigrateV1Options {
            path: a.path,
            project_name: a.project_name,
            lines: a.lines,
            all_lines: a.all_lines,
            history_depth: a.history_depth,
            skip_caches: a.skip_caches,
            skip_packs: a.skip_packs,
            no_materialize: a.no_materialize,
            verify: a.verify,
        },
    )
}

fn run_cli(cli: Cli) -> Result<i32> {
    let ctx = CliCtx::resolve(cli.home, cli.project, cli.line, cli.json)?;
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
        Cmd::Fork {
            name,
            from,
            from_line,
            attach,
            mount,
            no_private,
            read_only,
            allow_write,
            deny_write,
            list,
            remote,
            socket,
            pod_id,
            cache_name,
            target_path,
            workspace,
            s3,
            tree_id,
            from_state,
            extra_lower,
            mode,
            skip_git_mtime_sync,
            mount_crash,
        } => cmd_surface::cmd_fork(
            &ctx,
            cmd_surface::ForkOptions {
                name,
                from,
                from_line,
                attach,
                mount,
                no_private,
                read_only,
                allow_write,
                deny_write,
                list,
                remote,
                socket,
                pod_id,
                cache_name,
                target_path,
                workspace,
                s3,
                tree_id,
                from_state,
                extra_lower,
                mode,
                skip_git_mtime_sync,
                mount_crash,
            },
        )?,
        Cmd::Close {
            name,
            force,
            reason,
            pod_id,
            socket,
        } => cmd_surface::cmd_close(&ctx, name, force, reason, pod_id, socket)?,
        Cmd::Snap {
            message,
            message_flag,
            layer,
            amend,
            allow_mixed,
            checkpoint,
            artifact,
            format,
            sweep,
            workspace,
            image_path,
            pod_id,
            socket,
            img,
            notes,
            paths,
        } => cmd_surface::cmd_snap(
            &ctx,
            cmd_surface::SnapOptions {
                message,
                message_flag,
                layer,
                amend,
                allow_mixed,
                checkpoint,
                artifact,
                format,
                sweep,
                workspace,
                image_path,
                pod_id,
                socket,
                remote: img.remote,
                s3: img.s3,
                push_oci: img.push_oci,
                oci_token: img.oci_token,
                arch: img.arch,
                os: img.os,
                entrypoint: img.entrypoint,
                cmd: img.cmd,
                env: img.env,
                workdir: img.workdir,
                user: img.user,
                notes,
                paths,
            },
        )?,
        Cmd::Status { path } => cmd_vcs::cmd_status(&ctx, path)?,
        Cmd::Diff {
            rev1,
            rev2,
            layer,
            path,
            mut paths,
        } => {
            if let Some(p) = path {
                paths.insert(0, p);
            }
            cmd_vcs::cmd_diff(&ctx, rev1, rev2, layer, paths)?
        }
        Cmd::Log {
            revset,
            layer,
            limit,
            author,
            since,
            until,
            grep,
            path,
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
                    paths,
                },
            )?
        }
        Cmd::Undo {
            log,
            limit,
            checkpoint,
            checkpoints,
            reason,
            expected_op_id,
        } => cmd_surface::cmd_undo_surface(
            &ctx,
            log,
            limit,
            checkpoint,
            checkpoints,
            reason,
            expected_op_id,
        )?,
        Cmd::Run {
            rev,
            check,
            memo,
            bisect,
            on_peer,
            freeze_on_fail,
            save_caches,
            keep,
            sandbox,
            no_private,
            no_net,
            exclusive,
            slots,
            no_lease,
            workspace,
            remote,
            env_keys,
            exclude,
            extra_inputs,
            cache_failures,
            no_cache,
            socket,
            command,
        } => {
            return cmd_surface::cmd_run_unified(
                &ctx,
                cmd_surface::UnifiedRunOptions {
                    rev,
                    check,
                    memo,
                    bisect,
                    on_peer,
                    freeze_on_fail,
                    save_caches,
                    keep,
                    sandbox,
                    no_private,
                    no_net,
                    exclusive,
                    slots,
                    no_lease,
                    workspace,
                    remote,
                    env_keys,
                    exclude,
                    extra_inputs,
                    cache_failures,
                    no_cache,
                    socket,
                    command,
                },
            );
        }
        Cmd::Layer { sub } => match sub {
            LayerCmd::List => cmd_vcs::cmd_layer_list(&ctx)?,
            LayerCmd::Create {
                name,
                paths,
                remote,
                visibility,
                from_git,
                max_cache_gb,
            } => cmd_vcs::cmd_layer_create(
                &ctx,
                name,
                paths,
                remote,
                visibility,
                from_git,
                max_cache_gb,
            )?,
            LayerCmd::Grant { layer, peer_id } => cmd_vcs::cmd_layer_grant(&ctx, layer, peer_id)?,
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
        Cmd::Land {
            rev,
            target,
            expect,
            queue,
            title,
            speculative,
            max_parallel,
            peers,
            drain,
            list_queue,
        } => cmd_surface::cmd_land(
            &ctx,
            rev,
            target,
            expect,
            queue,
            title,
            speculative,
            max_parallel,
            peers,
            drain,
            list_queue,
        )?,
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
            oci_token,
            arch,
            os,
            entrypoint,
            cmd,
            env,
            workdir,
            user,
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
            oci_token,
            arch,
            os,
            entrypoint,
            cmd,
            env,
            workdir,
            user,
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
                cmd_net::PeerServeOptions {
                    listen,
                    enable_pair: true,
                    pair_caps: None,
                    pair_layers: layers,
                    pair_ttl: ttl,
                    pair_project,
                    keep_cache_entries: 0,
                    gc_interval_secs: 0,
                    gc_grace_secs: 600,
                    prewarm_pool: false,
                },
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
            TrustCmd::Gate(a) => cmd_collab::cmd_protect(&ctx, a.ref_name, a.checks, a.require_review, a.clear)?,
            TrustCmd::Remote { sub } => dispatch_remote_cmd(&ctx, sub)?,
        },
        Cmd::Mcp { sub } => match sub {
            McpCmd::Serve => mcp::cmd_mcp_serve(&ctx)?,
        },
        Cmd::Daemon { sub } => match sub {
            DaemonCmd::Start {
                role,
                listen,
                autoupdate,
                autoupdate_interval_secs,
                pair,
                layers,
                ttl,
                pair_project,
                keep_cache_entries,
                gc_interval_secs,
                gc_grace_secs,
                prewarm_pool,
                socket,
                data_root,
                mount_root,
                peer,
                s3,
                mem_cache_mb,
                uid,
                gid,
                metrics_listen,
                block_backend,
                snapshotter,
                snapshotter_socket,
                snapshotter_root,
            } => cmd_surface::cmd_daemon_start(
                &ctx,
                cmd_surface::DaemonStartOptions {
                    role,
                    listen,
                    autoupdate,
                    autoupdate_interval_secs,
                    pair,
                    layers,
                    ttl,
                    pair_project,
                    keep_cache_entries,
                    gc_interval_secs,
                    gc_grace_secs,
                    prewarm_pool,
                    socket,
                    data_root,
                    mount_root,
                    peer,
                    s3,
                    mem_cache_mb,
                    uid,
                    gid,
                    metrics_listen,
                    block_backend,
                    snapshotter,
                    snapshotter_socket,
                    snapshotter_root,
                },
            )?,
            DaemonCmd::Stop => cmd_net::cmd_host_stop(&ctx)?,
            DaemonCmd::Status { role, socket } => {
                cmd_surface::cmd_daemon_status(&ctx, role, socket)?
            }
        },
        Cmd::Sys { sub } => match sub {
            SysCmd::Gc(a) => cmd_net::cmd_gc(&ctx, a.stats, a.grace_secs, a.max_cache_gb)?,
            SysCmd::Sweep { name } => cmd_collab::cmd_cache_sweep(&ctx, name)?,
            SysCmd::Stats => cmd_collab::cmd_cache_stats(&ctx)?,
            SysCmd::Doctor => cmd_net::cmd_doctor(&ctx)?,
            SysCmd::Config { sub } => dispatch_config_cmd(&ctx, sub)?,
            SysCmd::Update(a) => cmd_surface::cmd_sys_update(&ctx, a.source, a.version, a.check, a.force, a.target)?,
            SysCmd::Version => cmd_surface::print_version(),
            SysCmd::Watch(a) => cmd_vcs::cmd_watch(&ctx, a.once, a.interval_ms)?,
        },
        Cmd::Git { sub } => match sub {
            GitBridgeCmd::Fsmonitor { version, token } => cmd_vcs::cmd_fsmonitor(&ctx, version, token)?,
            GitBridgeCmd::RevParse(a) => cmd_vcs::cmd_rev_parse(&ctx, a.rev, a.layer, a.short)?,
            GitBridgeCmd::ImportV1(a) => dispatch_import_v1(&ctx, a)?,
            GitBridgeCmd::Show(a) => cmd_vcs::cmd_show(&ctx, a.rev, a.layer)?,
            GitBridgeCmd::Blame(a) => cmd_vcs::cmd_blame(&ctx, a.path, a.rev, a.layer)?,
            GitBridgeCmd::Ref { sub } => dispatch_ref_cmd(&ctx, sub)?,
            GitBridgeCmd::Tag { name, rev } => cmd_vcs::cmd_tag(&ctx, name, rev)?,
            GitBridgeCmd::Stash { sub } => dispatch_stash_cmd(&ctx, sub)?,
            GitBridgeCmd::Rebase { onto } => cmd_vcs::cmd_rebase(&ctx, onto)?,
            GitBridgeCmd::CherryPick { rev } => cmd_vcs::cmd_cherry_pick(&ctx, rev)?,
            GitBridgeCmd::Revert { rev } => cmd_vcs::cmd_revert(&ctx, rev)?,
        },

        // =====================================================================
        // Hidden Legacy v2 Aliases
        // =====================================================================
        Cmd::Init { name, from_git } => cmd_vcs::cmd_init(&ctx, name, from_git)?,
        Cmd::Commit {
            message,
            layer,
            amend,
            allow_mixed,
            paths,
        } => cmd_vcs::cmd_commit(&ctx, message, layer, amend, allow_mixed, paths)?,
        Cmd::Show(a) => cmd_vcs::cmd_show(&ctx, a.rev, a.layer)?,
        Cmd::Blame(a) => cmd_vcs::cmd_blame(&ctx, a.path, a.rev, a.layer)?,
        Cmd::Why {
            path,
            rev,
            lines,
            layer,
        } => cmd_vcs::cmd_why(&ctx, path, rev, lines, layer)?,
        Cmd::Merge {
            rev,
            queue,
            target,
            title,
            expect,
        } => cmd_vcs::cmd_merge(
            &ctx,
            Some(rev),
            queue,
            if queue { Some(target) } else { None },
            title,
            expect,
        )?,
        Cmd::Rebase { onto } => cmd_vcs::cmd_rebase(&ctx, onto)?,
        Cmd::Stash { sub } => dispatch_stash_cmd(&ctx, sub)?,
        Cmd::CherryPick { rev } => cmd_vcs::cmd_cherry_pick(&ctx, rev)?,
        Cmd::Revert { rev } => cmd_vcs::cmd_revert(&ctx, rev)?,
        Cmd::Op { sub } => match sub {
            OpCmd::Log { limit } => cmd_vcs::cmd_op_log(&ctx, limit)?,
        },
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
            )?,
            LineCmd::List => cmd_vcs::cmd_line_list(&ctx)?,
            LineCmd::Delete { name, force } => cmd_vcs::cmd_line_delete(&ctx, name, force)?,
            LineCmd::Fork { dst, from_line } => cmd_vcs::cmd_line_fork(&ctx, dst, from_line)?,
        },
        Cmd::Checkpoint { sub } => match sub {
            CheckpointCmd::Save { message } => cmd_vcs::cmd_checkpoint_save(&ctx, message)?,
            CheckpointCmd::Rollback { epoch } => cmd_vcs::cmd_checkpoint_rollback(&ctx, epoch)?,
            CheckpointCmd::List => cmd_vcs::cmd_checkpoint_list(&ctx)?,
        },
        Cmd::Ref { sub } => dispatch_ref_cmd(&ctx, sub)?,
        Cmd::Tag { name, rev } => cmd_vcs::cmd_tag(&ctx, name, rev)?,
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
            CacheCmd::Sweep { name } => cmd_collab::cmd_cache_sweep(&ctx, name)?,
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
        Cmd::Change { sub } => match sub {
            ChangeCmd::Open {
                rev,
                target,
                title,
                body,
                expect,
            } => cmd_collab::cmd_change_open(&ctx, rev, target, title, body, expect)?,
            ChangeCmd::List { status } => cmd_collab::cmd_change_list(&ctx, status)?,
            ChangeCmd::Show { id } => cmd_collab::cmd_change_show(&ctx, id)?,
            ChangeCmd::Close { id } => cmd_collab::cmd_change_close(&ctx, id)?,
        },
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
        Cmd::Update(a) => cmd_release::cmd_self_update(&ctx, a.source, a.version, a.check, a.force, a.target)?,
        Cmd::Screenshot {
            target_id,
            target_kind,
            file,
            caption,
        } => cmd_collab::cmd_screenshot(&ctx, target_kind, target_id, file, caption)?,
        Cmd::Protect(a) => cmd_collab::cmd_protect(&ctx, a.ref_name, a.checks, a.require_review, a.clear)?,
        Cmd::Node { sub } => match sub {
            NodeCmd::Serve {
                socket,
                data_root,
                mount_root,
                peer,
                s3,
                mem_cache_mb,
                uid,
                gid,
                metrics_listen,
                block_backend,
            } => cmd_node::cmd_node_serve(
                &ctx,
                socket,
                data_root,
                mount_root,
                peer,
                s3,
                mem_cache_mb,
                uid,
                gid,
                metrics_listen,
                block_backend,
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
                &ctx, layers, img.arch, img.os, img.entrypoint, img.cmd, img.env, img.workdir,
                img.user, img.remote, img.s3, img.push_oci, img.oci_token,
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
        Cmd::Memo { sub } => match sub {
            MemoCmd::Run {
                name,
                workspace,
                env_keys,
                exclude,
                extra_inputs,
                remote,
                cache_failures,
                no_cache,
                command,
            } => {
                let code = cmd_node::cmd_memo_run(
                    &ctx,
                    name,
                    workspace,
                    env_keys,
                    exclude,
                    extra_inputs,
                    remote,
                    cache_failures,
                    no_cache,
                    Vec::new(),
                    command,
                )?;
                return Ok(code);
            }
        },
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
            PeerCmd::Serve {
                listen,
                pair,
                layers,
                ttl,
                pair_project,
                keep_cache_entries,
                gc_interval_secs,
                gc_grace_secs,
                prewarm_pool,
            } => cmd_net::cmd_peer_serve(
                &ctx,
                cmd_net::PeerServeOptions {
                    listen,
                    enable_pair: pair,
                    pair_caps: None,
                    pair_layers: layers,
                    pair_ttl: ttl,
                    pair_project,
                    keep_cache_entries,
                    gc_interval_secs,
                    gc_grace_secs,
                    prewarm_pool,
                },
            )?,
            PeerCmd::Join { addr, code, layers } => cmd_net::cmd_peer_join(&ctx, addr, code, layers)?,
            PeerCmd::List => cmd_net::cmd_peer_list(&ctx)?,
            PeerCmd::Grant { peer_id, caps } => cmd_net::cmd_peer_grant(&ctx, peer_id, caps)?,
        },
        Cmd::Remote { sub } => dispatch_remote_cmd(&ctx, sub)?,
        Cmd::Fetch { remote, caches } => cmd_net::cmd_fetch(&ctx, remote, caches)?,
        Cmd::Clone {
            source,
            project,
            lazy,
            remote_name,
            priority,
        } => cmd_net::cmd_clone(&ctx, source, project, lazy, remote_name, priority)?,
        Cmd::Watch(a) => cmd_vcs::cmd_watch(&ctx, a.once, a.interval_ms)?,
        Cmd::Version => cmd_surface::print_version(),
        Cmd::Fsmonitor { version, token } => cmd_vcs::cmd_fsmonitor(&ctx, version, token)?,
        Cmd::Host { sub } => match sub {
            HostCmd::Start {
                listen,
                autoupdate,
                autoupdate_interval_secs,
            } => cmd_net::cmd_host_start(&ctx, listen, autoupdate, autoupdate_interval_secs)?,
            HostCmd::Status => cmd_net::cmd_host_status(&ctx)?,
            HostCmd::Stop => cmd_net::cmd_host_stop(&ctx)?,
        },
        Cmd::Doctor => cmd_net::cmd_doctor(&ctx)?,
        Cmd::Gc(a) => cmd_net::cmd_gc(&ctx, a.stats, a.grace_secs, a.max_cache_gb)?,
        Cmd::RevParse(a) => cmd_vcs::cmd_rev_parse(&ctx, a.rev, a.layer, a.short)?,
        Cmd::Config { sub } => dispatch_config_cmd(&ctx, sub)?,
        Cmd::MigrateV1(a) => dispatch_import_v1(&ctx, a)?,
    }
    Ok(0)
}

fn main() -> ExitCode {
    if let Some(code) = maybe_dispatch_layr_cc() {
        return code;
    }
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run_cli(cli) {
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
            ExitCode::from(1)
        }
    }
}
