<h1 align="center">Layr</h1>

<p align="center">
  <b>Unified copy-on-write state system for code, stacked layers, build caches, and AI agents.</b><br>
  Instant CoW workspaces, zero-leak stacked Git &amp; E2EE private layers, content-addressed build caches, and a symmetric Ed25519 peer mesh — 100% Git-compatible.
</p>

<p align="center">
  <a href="https://github.com/ifdotpy/layr/blob/main/LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <img alt="Version: v2.4.0" src="https://img.shields.io/badge/version-v2.4.0-brightgreen">
  <img alt="Platforms: Linux and macOS" src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS-lightgrey">
</p>

## Why Layr

Git was designed for one developer, one checkout, and hand-edited source files. Modern engineering runs dozens of parallel AI agents, multi-gigabyte build caches, multi-audience repositories, and ephemeral CI pods. **Layr v2.4.0** unifies them into one content-addressed state engine:

- **Millisecond CoW workspaces (`layr fork`).** Every workspace is a real folder backed by `LayrFS` (Linux FUSE3 with `io_uring` and automatic `allow_other` fallback; macOS FSKit / APFS CoW) sharing one deduplicated object pool and deterministic `mtime` so incremental builds stay warm.
- **Built for parallel AI agents.** Give each agent an isolated workspace with write-policy globs (`--allow-write`, `--no-private`), watch cross-workspace collisions in `O(dirty)` via `layr status`, undo any mistake with `layr undo`, or plug agents directly into `layr mcp serve`.
- **Zero-leak stacked layers ([ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md)).** Project `public` (`main`), `git`-backed access layers (separate private Git remotes, no submodules), and `private` end-to-end encrypted layers (`XChaCha20-Poly1305`) into one unified directory tree with independent DAGs and strict zero-leak `git://` push guards.
- **First-class build caches & `layr-cc` Direct Mode.** Share compilation outputs across machines and CI via the local `cc.sock` daemon, paired LAN peers, S3, or [Layr Cloud](https://cloud.layr.ws/) — with zero 10 GB cache caps.
- **EKS / CI node daemon & `crash:<id>` replay.** Stream EROFS + overlayfs workspaces and `containerd` images on demand with self-learning hot-set prefetch, Prometheus `/metrics`, and signed crash snapshots you can `layr fork` locally in milliseconds.

## Install

```sh
curl -fsSL https://cloud.layr.ws/p/layr/install.sh | sh
```

The installer places `layr` and the sibling `layr-cc` multicall symlink on your `PATH`. Keep binaries current with `layr sys update`.

Or build from source ([github.com/ifdotpy/layr](https://github.com/ifdotpy/layr)):

```sh
git clone https://github.com/ifdotpy/layr.git
cd layr/v2 && cargo build --release -p layr-cli
```

| Platform | VFS / CoW Backend | Notes |
|---|---|---|
| **Linux** (`x86_64` / `arm64`) | `LayrFS` over FUSE3 + `io_uring` (auto `/dev/fuse` & `allow_other` fallback); EROFS + overlayfs on EKS/CI nodes | Works unprivileged out of the box; set `user_allow_other` in `/etc/fuse.conf` or `LAYR_FUSE_ALLOW_OTHER=0\|1` to control multi-user mounts |
| **macOS** (Apple Silicon) | `LayrFS` (FSKit on macOS 27+) / APFS clonefile CoW | Zero root required; optional `layr-<version>.pkg` bundles the FSKit extension |

---

## 3-Minute Quickstart

```sh
# 1. Start the local daemon (LayrFS mounts, LAN peer server, cc.sock fast path)
layr daemon start --role local

# 2. Import a local Git repo or lazily open a remote (peer://, git://, s3://)
layr new my-app --from-git ~/src/my-app

# 3. Fork an instant CoW workspace with warm build caches
layr fork fix-parser --mount target
cd ~/.layr/projects/my-app/lines/fix-parser

# 4. Edit files, inspect status + live overlap radar, and view diffs
$EDITOR src/parser.rs
layr status
layr diff

# 5. Snapshot code (advances HEAD) and run verified checks
layr snap -m "Fix parser edge case"
layr run --check test

# 6. Open a review, land atomically with compare-and-swap, push to Git, and close
layr review open --title "Fix parser edge case"
layr land --expect "$(layr git rev-parse main)"
layr push origin
layr close fix-parser
```

---

## Workflows & Examples

### 1. Parallel AI Agents, Overlap Radar, Undo & Native MCP

Spawn isolated workspaces per agent with kernel-enforced write boundaries, detect overlapping edits before merge time, roll back instantly, and expose Layr natively over MCP:

```sh
# Fork two isolated agent workspaces sharing one deduplicated object pool
layr fork agent-auth --mount target --allow-write "crates/auth/**"
layr fork agent-ui   --mount target --no-private --allow-write "web/**"

# Live O(dirty) overlap radar shows any files edited concurrently in other workspaces
layr status

# Save a 1 ms checkpoint before a risky refactor — roll back or undo any operation atomically
layr snap --checkpoint -m "before agent refactor"
layr undo --checkpoint 0       # restore checkpoint epoch 0 in milliseconds
layr undo --log                # inspect the full operation log
layr undo                      # atomically reverse the last Layr operation

# Start the native Model Context Protocol (MCP) stdio JSON-RPC 2.0 server
layr mcp serve
```

Point any MCP-compatible agent (Claude Code, Cursor, Windsurf, custom orchestrators) at `layr mcp serve`:

```json
{
  "mcpServers": {
    "layr": {
      "command": "layr",
      "args": ["mcp", "serve"]
    }
  }
}
```

Exposed tools: `layr_status`, `layr_fork`, `layr_close`, `layr_snap`, `layr_undo`, `layr_diff`, `layr_log`, `layr_run`, `layr_land`, and `layr_sys_stats`.

---

### 2. Stacked Public, Git Access (ADR-0009) & E2EE Private Layers

Combine public code (`main`), access-controlled internal folders backed by their own private Git repositories ([ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md)), and zero-knowledge encrypted secrets (`XChaCha20-Poly1305`) inside one working tree — with zero submodules and zero cross-layer leaks:

```sh
# Add a Git-backed access layer (dedicated private GitHub repo, native PRs & RBAC)
layr layer create internal \
  --visibility git \
  --paths "internal/**" \
  --remote git@github.com:org/my-app-internal.git

# Add a zero-knowledge E2EE private layer (never touches a Git forge)
layr layer create secrets \
  --visibility private \
  --paths ".env*,secrets/**"

# Inspect the stacked layer table
layr layer list

# Snapshots stay strictly scoped per layer (cross-layer edits are blocked by default)
layr snap --layer internal -m "Add internal billing hook"
layr snap --layer secrets  -m "Rotate staging API token"

# Zero-leak push: `origin` (git://) receives ONLY canonical `main` Git commits —
# `internal` and `secrets` blobs/history can never leak into the public repo.
layr push origin

# Push the `internal` layer to its dedicated private Git remote
layr push origin --layer internal

# Push the E2EE `secrets` layer over peer://, s3://, or Layr Cloud
layr push vault --layer secrets
```

External contributors or scoped agents who lack access to `internal` or `secrets` still `layr pull` cleanly — Layr mounts only their authorized layers into the working copy.

---

### 3. `layr-cc` Direct Mode, `cc.sock` Daemon & Peer Mesh

Accelerate C/C++/Rust compilation across laptops, workstations, and LAN build boxes with `layr-cc` Direct Mode over the local `cc.sock` Unix domain socket (zero per-invocation SQLite/Tokio/TLS startup overhead, async peer write-through):

```sh
# 1. Run the local daemon (serves LayrFS + PeerServer :7420 + ~/.layr/cc.sock)
layr daemon start --role local

# 2. Wrap your compiler or Rust builds with `layr-cc`
CC="layr-cc clang" CXX="layr-cc clang++" ninja -C build
RUSTC_WRAPPER=layr-cc cargo build --workspace

# 3. Inspect Direct Mode and peer remote cache hit rates
layr sys stats
```

Build a zero-config Ed25519/X25519 peer mesh with role-scoped invites and instant revocation:

```sh
# On your workstation / build server: generate a scoped contributor invite
layr trust invite --role contributor

# On a teammate's laptop or CI runner: join the mesh using the one-time code
layr trust join 10.0.1.42:7420 <INVITE_CODE>

# Inspect paired peers or revoke access immediately
layr trust peers
layr trust revoke <PEER_ID>
```

---

### 4. EKS / CI Node Daemon, Self-Learning Prefetch, `crash:<id>` Replay & Prometheus `/metrics`

Run `layr daemon` in `node` role on Kubernetes / EKS workers or CI hosts to serve instant EROFS + overlayfs pod workspaces and `containerd` images directly from your peer mesh or S3:

```sh
# Start the EKS/CI node daemon with the containerd v2 proxy snapshotter
layr daemon start \
  --role node \
  --snapshotter \
  --peer peer://builder-1:7420 \
  --s3 s3://acme-layr-cache/prod \
  --mem-cache-mb 2048

# Check daemon health, active pod mounts, and NVMe pool stats
layr daemon status --role node
```

Key node capabilities:
- **Self-learning hot-set prefetch:** Eagerly warms EROFS metadata and learned hot chunk sets into RAM/NVMe with single-flight deduplication so `cargo`, `ninja`, and test runners hit local memory instead of network RTT.
- **Prometheus `/metrics`:** Exposes scrape-ready metrics for cache hit ratios, chunk fetch latency, hot-set prefetch efficiency, active pod mounts, and NVMe pool occupancy.
- **Instant `crash:<id>` replay:** Freeze any failing CI run into a signed, content-addressed snapshot and fork the exact failing filesystem onto your laptop in seconds:

```sh
# In CI: automatically freeze workspace + dirty state on non-zero exit
layr run --check e2e --freeze-on-fail
# -> prints: crash:0195a3f0-...

# Locally on your laptop: mount/fork the exact failing state to debug immediately
layr fork debug-e2e --from crash:0195a3f0-... --remote peer://ci-node:7420
```

---

## Unified CLI Reference (v2.4.0)

| Group | Command | Purpose |
|---|---|---|
| **Workspaces & State** | `layr new` | Create a project or lazily open a remote (`peer://`, `git://`, `s3://`) |
| | `layr fork` | Open an instant CoW workspace (code + layers + warm caches, or `crash:<id>`) |
| | `layr close` | Close and remove a local workspace (or unmount a node pod) |
| | `layr snap` | Snapshot code (`HEAD`), 1 ms `--checkpoint`, or binary `--artifact` (`tree`, `erofs`, `ext4`, `crash`) |
| | `layr status` | Working copy status, stacked layers, and live `O(dirty)` overlap radar |
| | `layr diff` | Unified diff of working copy or between revisions |
| | `layr log` | Commit history with revsets (`@`, `main..@`, `conflicts()`, `author(x)`) |
| | `layr undo` | Atomically undo operations (`--log`), or roll back `--checkpoint <epoch>` |
| **Compute** | `layr run` | Run checks/commands (`--check`, `--memo`, `--on <peer>`, `--freeze-on-fail`, `--bisect`, `--sandbox`) |
| **Stacked Layers** | `layr layer` | Manage `public`, Git-backed (`--visibility git`), and E2EE `private` layers |
| **Delivery & Review** | `layr review` | Signed changes & verdicts (`open`, `ls`, `show`, `approve`, `request-changes`, `comment`, `attach`) |
| | `layr land` | Land into a target branch with `--expect` CAS, `--queue`, `--speculative`, and `--peers` |
| | `layr release` | Attach signed artifacts to a tag or publish directly to Layr Cloud (`--public-url`) |
| **Network** | `layr pull` | Read-only sync inward from `peer://`, `s3://`, or `git://` (never writes outward) |
| | `layr push` | Explicit publish outward (`git://` zero-leak + `--expect`, `peer://`, `s3://`, `oci://`) |
| **Trust & Operations** | `layr trust` | Peer identity & mesh (`id`, `invite`, `pair`, `join`, `peers`, `grant`, `revoke`, `gate`, `remote`) |
| | `layr daemon` | Unified background daemon (`start --role local\|peer\|node`, `stop`, `status`) |
| | `layr sys` | Maintenance & diagnostics (`gc`, `sweep`, `stats`, `doctor`, `config`, `update`, `version`, `watch`) |
| | `layr git` | Git bridge & plumbing (`fsmonitor`, `rev-parse`, `import-v1`, `show`, `blame`, `ref`, `tag`, `stash`, `rebase`, `cherry-pick`, `revert`) |
| | `layr mcp` | Native Model Context Protocol stdio JSON-RPC 2.0 server (`layr mcp serve`) |

> **Backwards-compatible hidden aliases:** All legacy v2 commands (`commit`, `line`, `merge`, `cache`, `peer`, `host`, `node`, `debug`, as well as `init`, `clone`, `fetch`, `remote`, `change`, `queue`, `protect`, `bisect`, `doctor`, `gc`, `update`, `watch`, `show`, `blame`, `ref`, `tag`, `stash`, `rebase`, `cherry-pick`, `revert`, `op`, `checkpoint`) remain **100% supported** as hidden CLI aliases so existing scripts, editors, and CI jobs keep working without changes.

---

## Architecture & ADRs

Layr stores all canonical Git objects and encrypted private objects in a single content-addressed `ObjectPool` (`~/.layr/objects`) paired with a per-project SQLite WAL database — no global lock, millisecond transactions, and exact canonical Git SHA-1 identity on `main` and `git`-backed layers.

| ADR | Topic |
|---|---|
| [ADR-0001](docs/adr/0001-vision-and-core-ontology.md) | Vision, Target Workload, and Core Ontology |
| [ADR-0002](docs/adr/0002-storage-and-daemonless-concurrency.md) | Content-Addressed Storage, Per-Project WAL State, and Concurrency |
| [ADR-0003](docs/adr/0003-stacked-layers-and-git-compatibility.md) | Stacked Source Layers, Independent DAGs, and Zero-Leak Git Compatibility |
| [ADR-0004](docs/adr/0004-working-copy-ergonomics-and-local-lines.md) | Working-Copy Ergonomics, `undo`, and Local Lines |
| [ADR-0005](docs/adr/0005-layrfs-deterministic-mtime-and-overlap-radar.md) | Cross-Platform `LayrFS`, Deterministic `mtime`, and `O(1)` Overlap Radar |
| [ADR-0006](docs/adr/0006-first-class-build-caches-and-atomic-warm-merge.md) | First-Class Build Caches, `layr-cc`, and Atomic Warm Merge |
| [ADR-0007](docs/adr/0007-unified-run-and-actor-collaboration.md) | Unified `Run` Execution (`--on <peer>`) and Signed Collaboration |
| [ADR-0008](docs/adr/0008-peer-identity-and-symmetric-remote-mesh.md) | Cryptographic Ed25519/X25519 Peer Identity and Symmetric Mesh |
| [ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md) | Git-Backed Access Layers and Cloud Accelerator Boundary |

Browse the complete [ADR Index](docs/adr/README.md) for invariants and trade-offs.

## Layr Cloud

[Layr Cloud](https://cloud.layr.ws/) accelerates teams without replacing your Git forge ([ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md)):

- Unlimited content-addressed build caches (`layr snap --artifact`, `layr-cc`, `layr run --memo`) over HTTP/2 + S3/CDN;
- Zero-knowledge storage and Ed25519 peer sync for E2EE `private` layers;
- Warm Spot/local runners executing `layr run --sandbox` and reporting native GitHub Check Runs;
- Two-phase public release hosting (`/p/<project>/install.sh`, `layr sys update`).

## Contributing

```sh
cd v2
cargo test --workspace
```

Repository: [https://github.com/ifdotpy/layr](https://github.com/ifdotpy/layr)

## License

[MIT](LICENSE)
