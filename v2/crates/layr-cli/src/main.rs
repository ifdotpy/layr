mod cc_daemon;
mod cmd_collab;
mod cmd_net;
mod cmd_node;
mod cmd_release;
mod cmd_vcs;
mod context;
mod host_vfs;
mod import_v1;

use anyhow::Result;
use clap::{Parser, Subcommand};
use context::CliCtx;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "layr",
    version,
    about = "Layr — Daemonless Git-compatible stacked-layer VCS with first-class build caches and peer mesh"
)]
struct Cli {
    /// Override Layr v2 home directory (default: $LAYR_HOME or ~/.layr)
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    /// Target project name (auto-detected from cwd or $LAYR_PROJECT)
    #[arg(long, short = 'p', global = true)]
    project: Option<String>,

    /// Target local line name (auto-detected from cwd or $LAYR_LINE)
    #[arg(long, short = 'l', global = true)]
    line: Option<String>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Initialize a new Layr v2 project (or import from an existing Git repo)
    Init {
        name: Option<String>,
        #[arg(long)]
        from_git: Option<PathBuf>,
    },
    /// Show working copy status, stacked layers, and live overlap radar
    Status,
    /// Show unified diff of working copy or between two revisions
    Diff {
        rev1: Option<String>,
        rev2: Option<String>,
        #[arg(long)]
        layer: Option<String>,
    },
    /// Commit changes (automatically routed by layer with commit-message leak guard)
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
    /// Show commit history (supports revsets like @, main..@, conflicts(), author(x))
    Log {
        revset: Option<String>,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
    },
    /// Show commit details, files, and signed attachments
    Show {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long, default_value = "main")]
        layer: String,
    },
    /// Line-by-line commit attribution
    Blame { path: String },
    /// 3-way merge with first-class structured conflicts (or `--queue` to submit to merge queue)
    Merge {
        rev: String,
        #[arg(long)]
        queue: bool,
        #[arg(long, default_value = "refs/heads/main")]
        target: String,
        #[arg(long)]
        title: Option<String>,
        /// Expected current target OID (atomic CAS; refuses merge if target head changed)
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
    /// Rebase the current line onto another revision
    Rebase { onto: String },
    /// Stash working changes into unified `refs/stash/*`
    Stash {
        #[command(subcommand)]
        sub: StashCmd,
    },
    /// Apply a single commit onto the current line
    CherryPick { rev: String },
    /// Create a reverse commit undoing a revision
    Revert { rev: String },
    /// Atomically undo the last operation via `op_log`
    Undo,
    /// Inspect the operation log
    Op {
        #[command(subcommand)]
        sub: OpCmd,
    },
    /// Manage local lines (instant CoW working copies)
    Line {
        #[command(subcommand)]
        sub: LineCmd,
    },
    /// Instant 1-ms stacked working-copy checkpoints (`ADR-0005`)
    Checkpoint {
        #[command(subcommand)]
        sub: CheckpointCmd,
    },
    /// Manage unified refs (`refs/heads/*`, `refs/tags/*`, `refs/stash/*`, `refs/keep/*`)
    Ref {
        #[command(subcommand)]
        sub: RefCmd,
    },
    /// Create or list immutable Git tags
    Tag {
        name: Option<String>,
        rev: Option<String>,
    },
    /// Manage stacked public/encrypted layers
    Layer {
        #[command(subcommand)]
        sub: LayerCmd,
    },
    /// First-class build caches, `layr-cc` action cache, and `retest` (`ADR-0006`)
    Cache {
        #[command(subcommand)]
        sub: CacheCmd,
    },
    /// Unified ephemeral execution locally or on a LAN peer (`--on <peer>`, `ADR-0007`)
    Run {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long)]
        check: Option<String>,
        #[arg(long = "on")]
        on_peer: Option<String>,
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
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Automated binary search across commits using `layr run`
    Bisect {
        good: String,
        bad: String,
        #[arg(long = "on")]
        on_peer: Option<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Lightweight reviewable Changes (`ADR-0007`)
    Change {
        #[command(subcommand)]
        sub: ChangeCmd,
    },
    /// Automated merge queue with Atomic Merge-with-Warm-Cache (`ADR-0006`, `ADR-0007`)
    Queue {
        #[command(subcommand)]
        sub: QueueCmd,
    },
    /// Attach a signed Ed25519 review verdict to a Change
    Review {
        change_id: String,
        #[arg(long, default_value = "approve")]
        verdict: String,
        #[arg(long, default_value = "")]
        body: String,
    },
    /// Attach a signed comment to a commit or change
    Comment {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        body: String,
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
    /// Self-update layr from Layr Cloud (or custom release URL) with SHA-256 verification
    #[command(alias = "self-update", alias = "upgrade")]
    Update {
        /// Base project release URL (default: https://cloud.layr.ws/p/layr)
        #[arg(long, default_value = "https://cloud.layr.ws/p/layr")]
        source: String,
        /// Specific release tag (e.g. v2.0.7); defaults to latest
        #[arg(long)]
        version: Option<String>,
        /// Check whether an update is available without installing
        #[arg(long)]
        check: bool,
        /// Reinstall even if already at the target version
        #[arg(long)]
        force: bool,
        /// Target binary path to update (defaults to current executable)
        #[arg(long)]
        target: Option<PathBuf>,
    },
    /// Attach a signed screenshot blob to a commit or change
    Screenshot {
        target_id: String,
        #[arg(long, default_value = "change")]
        target_kind: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value = "")]
        caption: String,
    },
    /// Configure ref protection gates (required checks + review approval)
    Protect {
        ref_name: Option<String>,
        #[arg(long = "require", value_delimiter = ',')]
        checks: Vec<String>,
        #[arg(long)]
        require_review: bool,
    },
    /// Peer identity, 1-command LAN pairing, and HTTP/2 PeerServer (`ADR-0008`)
    Peer {
        #[command(subcommand)]
        sub: PeerCmd,
    },
    /// Cluster node CoW mount daemon (`layr-node-daemon`, EROFS + NBD + overlayfs / PGDATA CoW)
    Node {
        #[command(subcommand)]
        sub: NodeCmd,
    },
    /// Zero-Docker OCI image composer (`layr image compose` -> 64 KiB EROFS CAS + 2 KiB OCI manifest)
    Image {
        #[command(subcommand)]
        sub: ImageCmd,
    },
    /// `containerd` v2 proxy snapshotter (`layr snapshotter serve`) for lazy-paged EROFS images
    Snapshotter {
        #[command(subcommand)]
        sub: SnapshotterCmd,
    },
    /// Sound VFS memoization (`layr memo run` with `ENOENT` + Ed25519 attestation)
    Memo {
        #[command(subcommand)]
        sub: MemoCmd,
    },
    /// Instant crash-state snapshots (`layr debug freeze` / `restore`)
    Debug {
        #[command(subcommand)]
        sub: DebugCmd,
    },
    /// Symmetric remote mesh (`peer://`, `layr://`, `s3://`, `git://`)
    Remote {
        #[command(subcommand)]
        sub: RemoteCmd,
    },
    /// Push layers and objects to a remote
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
        /// Trim remote cache metadata (S3 meta.json) to newest N entries per (cache, os, arch, toolchain)
        #[arg(long)]
        keep_cache_entries: Option<usize>,
    },
    /// Fetch objects and refs from a remote without mutating lines
    Fetch {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
    },
    /// Fetch and advance clean line head from a remote
    Pull {
        remote: Option<String>,
        #[arg(long)]
        caches: bool,
    },
    /// Clone a project from a remote (supports `--lazy` zero-blob instant clone over LAN/S3)
    Clone {
        /// Remote name (already paired) or URL (`peer://...`, `layr://...`, `s3://...`)
        source: String,
        /// Project name
        project: String,
        /// Metadata-only zero-blob clone; files & chunks stream transparently on first read
        #[arg(long)]
        lazy: bool,
        /// Remote alias to save when `source` is a URL (default: `origin`)
        #[arg(long, default_value = "origin")]
        remote_name: String,
        /// Read-through cascade priority (lower = tried first; default 10 for LAN)
        #[arg(long, default_value_t = 10)]
        priority: u32,
    },
    /// Watch live O(dirty) file overlaps across all local lines (`ADR-0005`)
    Watch {
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
    },
    /// Print layr version and build identity
    Version,
    /// Git `core.fsmonitor` v2 hook (`ADR-0005`)
    Fsmonitor {
        version: u32,
        token: String,
    },
    /// Thin optional OS host (LayrFS/FUSE hub + HTTP/2 PeerServer, zero DB locks)
    Host {
        #[command(subcommand)]
        sub: HostCmd,
    },
    /// Diagnose Layr v2 storage, identity, Git interop, and VFS backend
    Doctor,
    /// Cross-project mark-and-sweep GC and cache LRU eviction
    Gc {
        #[arg(long)]
        stats: bool,
        #[arg(long, default_value_t = 3600)]
        grace_secs: u64,
        #[arg(long)]
        max_cache_gb: Option<u64>,
    },
    /// Resolve a revset (`@`, `main`, commit prefix, etc.) to its canonical commit OID
    RevParse {
        #[arg(default_value = "@")]
        rev: String,
        #[arg(long, default_value = "main")]
        layer: String,
        #[arg(long)]
        short: bool,
    },
    /// Inspect or update project `layr.toml` checks, protection, and settings
    Config {
        #[command(subcommand)]
        sub: ConfigCmd,
    },
    /// Non-destructive migration from a Layr v1 store (`LAYR_ROOT`) or Git repo into Layr v2
    #[command(alias = "import-v1")]
    MigrateV1 {
        /// Path to v1 store root (`LAYR_ROOT`), v1 project dir, or Git repository
        path: PathBuf,
        /// Filter or override project name
        #[arg(long = "project-name")]
        project_name: Option<String>,
        /// Comma-separated subset of v1 lines to migrate (default: `main` + recently active lines)
        #[arg(long, value_delimiter = ',')]
        lines: Vec<String>,
        /// Migrate all non-deleted lines recorded in v1 `layr.sqlite`
        #[arg(long)]
        all_lines: bool,
        /// Maximum number of historical commits to import into `meta.sqlite`
        #[arg(long, default_value_t = 50_000)]
        history_depth: usize,
        /// Skip migrating warm cache directories (`target`, `artifacts`, `node_modules`)
        #[arg(long)]
        skip_caches: bool,
        /// Skip reflinking historical Git packfiles into `<project>/git-packs`
        #[arg(long)]
        skip_packs: bool,
        /// Skip materializing working-tree files on disk (useful when mounting via LayrFS/FUSE3)
        #[arg(long)]
        no_materialize: bool,
        /// Verify tree file-count and Git OID parity between v1 `main` and v2 `main`
        #[arg(long)]
        verify: bool,
    },
}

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
        /// Omit private/encrypted layers from this line (agent isolation)
        #[arg(long)]
        no_private: bool,
        /// Mount this line read-only (VFS returns EROFS on any write)
        #[arg(long)]
        read_only: bool,
        /// Comma-separated glob allowlist for writes inside this line (VFS WritePolicy)
        #[arg(long = "allow-write", value_delimiter = ',')]
        allow_write: Vec<String>,
        /// Comma-separated glob denylist for writes inside this line (VFS WritePolicy)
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
    List,
    Create {
        name: String,
        #[arg(long, value_delimiter = ',')]
        paths: Vec<String>,
        /// Dedicated Git remote URL for a Git-backed stacked access layer (`visibility = "git"`, ADR-0009)
        #[arg(long)]
        remote: Option<String>,
        /// Layer visibility: `git` (dedicated Git remote) or `private` (client-side AEAD encrypted)
        #[arg(long)]
        visibility: Option<String>,
    },
    Grant {
        layer: String,
        peer_id: String,
    },
}

#[derive(Subcommand, Debug)]
enum CacheCmd {
    Save {
        name: Option<String>,
        /// Sweep stale/orphaned adapter artifacts before snapshotting the cache
        #[arg(long)]
        sweep: bool,
        /// Save directly from an existing Git workspace without `layr init --from-git`
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Also publish a chunked EROFS v1 image (`<name>-erofs`) for instant `<100ms` NodeDaemon mounts
        #[arg(long)]
        erofs: bool,
        /// Publish ONLY the chunked EROFS v1 image (`<name>-erofs`), skipping per-file cache tree save
        #[arg(long)]
        erofs_only: bool,
    },
    /// Chunk a raw ext4 disk image (e.g. warm PGDATA) into 64 KiB BLAKE3 CAS chunks for instant CoW mounts
    SaveExt4 {
        name: String,
        image_path: PathBuf,
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
    },
    Warm { name: Option<String> },
    /// Single-pass in-place streaming fetch + warm directly into a Git workspace (no `layr init` or local pool writes)
    FetchWarm {
        name: Option<String>,
        /// Remote URL (`peer://...`, `http://...`, `s3://...`) or configured remote alias
        #[arg(long)]
        remote: String,
        /// Existing Git workspace root directory where `<cache_path>` will be materialized
        #[arg(long, default_value = ".")]
        workspace: PathBuf,
        /// Cache path relative to workspace (defaults to `layr.toml` declaration or `target`)
        #[arg(long)]
        cache_path: Option<String>,
        /// Relocation adapter name (defaults to `layr.toml` declaration or `cargo`)
        #[arg(long)]
        adapter: Option<String>,
        /// Require strict Git commit ancestry match instead of falling back to newest platform cache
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
        /// Expected target ref OID when landing through the merge queue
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
        /// Expected target ref OID when draining the merge queue
        #[arg(long = "expect", alias = "expect-head")]
        expect: Option<String>,
    },
    List,
    Run {
        /// Test cumulative merge waves in parallel and land longest green prefix
        #[arg(long)]
        speculative: bool,
        /// Max concurrent speculative waves (default 4)
        #[arg(long, default_value_t = 4)]
        max_parallel: usize,
        /// Optional LAN peers to distribute speculative check runs across
        #[arg(long = "peers", value_delimiter = ',')]
        peers: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum NodeCmd {
    /// Run the per-node Unix-socket CoW mount daemon (`EROFS + NBD + overlayfs` / `ext4 CoW`)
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
    },
    /// Mount a chunked EROFS or writable block-CoW ext4 tree into a pod via `layr-node-daemon`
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
        #[arg(long = "extra-lower")]
        extra_lower: Vec<String>,
        #[arg(long, default_value = "erofs-overlay")]
        mode: String,
        #[arg(long)]
        skip_git_mtime_sync: bool,
    },
    /// Unmount and clean up a pod's CoW mount
    Unmount {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
        #[arg(long)]
        pod_id: String,
    },
    /// Freeze a pod's dirty CoW upperdir into a 32-byte `state_id` for job handoff or crash debug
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
    /// Query `layr-node-daemon` health, hit rates, and NVMe pool usage
    Status {
        #[arg(long, default_value = "/run/layr/api.sock")]
        socket: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum ImageCmd {
    /// Compose directories or tar layers into chunked EROFS CAS + publish 2 KiB OCI v1.1 manifest
    Compose {
        #[arg(long = "layer", required = true)]
        layers: Vec<PathBuf>,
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
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        s3: Option<String>,
        #[arg(long)]
        push_oci: Option<String>,
        #[arg(long)]
        oci_token: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SnapshotterCmd {
    /// Serve `containerd.services.snapshots.v1.Snapshots` gRPC over Unix socket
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
    /// Execute a command with VFS read/ENOENT/dir tracing and Ed25519 signed memoization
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
    /// Freeze a failing pod overlay and/or directory into a signed 32-byte `state_id`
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
    /// Restore a frozen crash snapshot by `state_id` with Ed25519 verification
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
        /// Retain at most N newest cache entries per (cache, os, arch, toolchain) during background GC (0 = unlimited)
        #[arg(long, default_value_t = 0)]
        keep_cache_entries: usize,
        /// Run background retention + cross-project ObjectPool GC every N seconds (0 = disabled)
        #[arg(long, default_value_t = 0)]
        gc_interval_secs: u64,
        /// Minimum age in seconds before unreferenced objects are deleted by background GC
        #[arg(long, default_value_t = 600)]
        gc_grace_secs: u64,
        /// Prewarm the OS page cache for ObjectPool blobs in the background on startup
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
        /// Save remote in project-local `layr.toml` instead of global `~/.layr/config.toml` (ADR-0009)
        #[arg(long)]
        local: bool,
    },
    List,
    Remove {
        name: String,
        /// Remove from project-local `layr.toml` instead of global `~/.layr/config.toml`
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand, Debug)]
enum HostCmd {
    Start {
        #[arg(long, default_value = "0.0.0.0:7420")]
        listen: String,
        /// Periodically check Layr Cloud for new layr releases and atomically self-update
        #[arg(long)]
        autoupdate: bool,
        /// Auto-update check interval in seconds (default: 86400 = 24h)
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
    List,
}

fn maybe_dispatch_layr_cc() -> Option<ExitCode> {
    let mut args = env::args();
    let argv0 = args.next()?;
    let bin_name = std::path::Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if bin_name != "layr-cc" && bin_name != "layr2-cc" {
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
                eprintln!("layr-cc: {e}");
                return Some(ExitCode::from(1));
            }
        }
    };

    if let Some(ref project) = project_opt {
        if let Some(code) = cc_daemon::try_exec_via_cc_daemon(&home, project, &compiler_args) {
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
            layr_cache::ActionCache::exec_compiler_with_remote(
                &repo.pool,
                &repo.db,
                &compiler_args,
                remote
                    .as_ref()
                    .map(|r| r as &dyn layr_cache::ActionCacheRemote),
            )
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

fn run_cli(cli: Cli) -> Result<i32> {
    let ctx = CliCtx::resolve(cli.home, cli.project, cli.line, cli.json)?;
    match cli.cmd {
        Cmd::Init { name, from_git } => cmd_vcs::cmd_init(&ctx, name, from_git)?,
        Cmd::Status => cmd_vcs::cmd_status(&ctx)?,
        Cmd::Diff { rev1, rev2, layer } => cmd_vcs::cmd_diff(&ctx, rev1, rev2, layer)?,
        Cmd::Commit { message, layer, amend, allow_mixed, paths } => {
            cmd_vcs::cmd_commit(&ctx, message, layer, amend, allow_mixed, paths)?
        }
        Cmd::Log { revset, layer, limit } => cmd_vcs::cmd_log(&ctx, revset, layer, limit)?,
        Cmd::Show { rev, layer } => cmd_vcs::cmd_show(&ctx, rev, layer)?,
        Cmd::Blame { path } => cmd_vcs::cmd_blame(&ctx, path)?,
        Cmd::Merge { rev, queue, target, title, expect } => {
            cmd_vcs::cmd_merge(&ctx, rev, queue, target, title, expect)?
        }
        Cmd::Rebase { onto } => cmd_vcs::cmd_rebase(&ctx, onto)?,
        Cmd::Stash { sub } => match sub {
            StashCmd::Push { message } => cmd_vcs::cmd_stash_push(&ctx, message)?,
            StashCmd::Pop { stash_ref } => cmd_vcs::cmd_stash_pop(&ctx, stash_ref)?,
            StashCmd::List => cmd_vcs::cmd_stash_list(&ctx)?,
        },
        Cmd::CherryPick { rev } => cmd_vcs::cmd_cherry_pick(&ctx, rev)?,
        Cmd::Revert { rev } => cmd_vcs::cmd_revert(&ctx, rev)?,
        Cmd::Undo => cmd_vcs::cmd_undo(&ctx)?,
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
        Cmd::Ref { sub } => match sub {
            RefCmd::Set { name, rev, layer, immutable } => {
                cmd_vcs::cmd_ref_set(&ctx, name, rev, layer, immutable)?
            }
            RefCmd::List { layer, prefix } => cmd_vcs::cmd_ref_list(&ctx, layer, prefix)?,
            RefCmd::Delete { name, layer } => cmd_vcs::cmd_ref_delete(&ctx, name, layer)?,
        },
        Cmd::Tag { name, rev } => cmd_vcs::cmd_tag(&ctx, name, rev)?,
        Cmd::Layer { sub } => match sub {
            LayerCmd::List => cmd_vcs::cmd_layer_list(&ctx)?,
            LayerCmd::Create {
                name,
                paths,
                remote,
                visibility,
            } => cmd_vcs::cmd_layer_create(&ctx, name, paths, remote, visibility)?,
            LayerCmd::Grant { layer, peer_id } => cmd_vcs::cmd_layer_grant(&ctx, layer, peer_id)?,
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
            CacheCmd::Sweep { name } => cmd_collab::cmd_cache_sweep(&ctx, name)?,
            CacheCmd::Clean => cmd_collab::cmd_cache_clean(&ctx)?,
            CacheCmd::Gc { max_gb } => cmd_collab::cmd_cache_gc(&ctx, max_gb)?,
            CacheCmd::Cc { args } => return cmd_collab::cmd_cache_cc(&ctx, args),
            CacheCmd::Retest { test_name, inputs, command } => {
                return cmd_collab::cmd_cache_retest(&ctx, test_name, inputs, command);
            }
        },
        Cmd::Run {
            rev,
            check,
            on_peer,
            save_caches,
            keep,
            sandbox,
            no_private,
            no_net,
            command,
        } => {
            return cmd_collab::cmd_run(
                &ctx,
                rev,
                check,
                on_peer,
                save_caches,
                keep,
                sandbox,
                no_private,
                no_net,
                command,
            );
        }
        Cmd::Bisect { good, bad, on_peer, command } => {
            cmd_collab::cmd_bisect(&ctx, good, bad, on_peer, command)?
        }
        Cmd::Change { sub } => match sub {
            ChangeCmd::Open { rev, target, title, body, expect } => {
                cmd_collab::cmd_change_open(&ctx, rev, target, title, body, expect)?
            }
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
        Cmd::Review { change_id, verdict, body } => {
            cmd_collab::cmd_review(&ctx, change_id, verdict, body)?
        }
        Cmd::Comment { target_id, target_kind, body } => {
            cmd_collab::cmd_comment(&ctx, target_kind, target_id, body)?
        }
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
        Cmd::Update {
            source,
            version,
            check,
            force,
            target,
        } => cmd_release::cmd_self_update(&ctx, source, version, check, force, target)?,
        Cmd::Screenshot { target_id, target_kind, file, caption } => {
            cmd_collab::cmd_screenshot(&ctx, target_kind, target_id, file, caption)?
        }
        Cmd::Protect { ref_name, checks, require_review } => {
            cmd_collab::cmd_protect(&ctx, ref_name, checks, require_review)?
        }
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
            ImageCmd::Compose {
                layers,
                arch,
                os,
                entrypoint,
                cmd,
                env,
                workdir,
                user,
                remote,
                s3,
                push_oci,
                oci_token,
            } => cmd_node::cmd_image_compose(
                &ctx, layers, arch, os, entrypoint, cmd, env, workdir, user, remote, s3, push_oci,
                oci_token,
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
        Cmd::Remote { sub } => match sub {
            RemoteCmd::Add {
                name,
                url,
                priority,
                layers,
                caches,
                local,
            } => cmd_net::cmd_remote_add(&ctx, name, url, priority, layers, caches, local)?,
            RemoteCmd::List => cmd_net::cmd_remote_list(&ctx)?,
            RemoteCmd::Remove { name, local } => cmd_net::cmd_remote_remove(&ctx, name, local)?,
        },
        Cmd::Push {
            remote,
            layers,
            caches,
            tags,
            all,
            expect,
            keep_cache_entries,
        } => cmd_net::cmd_push(&ctx, remote, layers, caches, tags, all, expect, keep_cache_entries)?,
        Cmd::Fetch { remote, caches } => cmd_net::cmd_fetch(&ctx, remote, caches)?,
        Cmd::Pull { remote, caches } => cmd_net::cmd_pull(&ctx, remote, caches)?,
        Cmd::Clone {
            source,
            project,
            lazy,
            remote_name,
            priority,
        } => cmd_net::cmd_clone(&ctx, source, project, lazy, remote_name, priority)?,
        Cmd::Watch { once, interval_ms } => cmd_vcs::cmd_watch(&ctx, once, interval_ms)?,
        Cmd::Version => {
            let build_id = option_env!("LAYR_BUILD_ID").unwrap_or("dev");
            println!(
                "layr version {} ({} {}-{})",
                env!("CARGO_PKG_VERSION"),
                build_id,
                std::env::consts::OS,
                std::env::consts::ARCH
            );
        }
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
        Cmd::Gc { stats, grace_secs, max_cache_gb } => {
            cmd_net::cmd_gc(&ctx, stats, grace_secs, max_cache_gb)?
        }
        Cmd::RevParse { rev, layer, short } => cmd_vcs::cmd_rev_parse(&ctx, rev, layer, short)?,
        Cmd::Config { sub } => match sub {
            ConfigCmd::Get { key } => cmd_vcs::cmd_config_get(&ctx, key)?,
            ConfigCmd::Set { key, value } => cmd_vcs::cmd_config_set(&ctx, key, value)?,
            ConfigCmd::List => cmd_vcs::cmd_config_list(&ctx)?,
        },
        Cmd::MigrateV1 {
            path,
            project_name,
            lines,
            all_lines,
            history_depth,
            skip_caches,
            skip_packs,
            no_materialize,
            verify,
        } => import_v1::cmd_migrate_v1(
            &ctx,
            import_v1::MigrateV1Options {
                path,
                project_name,
                lines,
                all_lines,
                history_depth,
                skip_caches,
                skip_packs,
                no_materialize,
                verify,
            },
        )?,
    }
    Ok(0)
}

fn main() -> ExitCode {
    if let Some(code) = maybe_dispatch_layr_cc() {
        return code;
    }
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}
