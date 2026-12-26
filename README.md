<h1 align="center">Layr</h1>

<p align="center">
  <b>The Copy-on-Write State Engine for Software Engineering.</b><br>
  One content-addressed store for source code, stacked access layers, build caches, live databases, container images, and AI agent fleets — bit-for-bit compatible with Git and OCI.
</p>

<p align="center">
  <a href="https://github.com/ifdotpy/layr/blob/main/LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <a href="https://github.com/ifdotpy/layr/releases/latest"><img alt="Latest Release" src="https://img.shields.io/github/v/release/ifdotpy/layr?color=brightgreen"></a>
  <img alt="Platforms: Linux and macOS" src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS-lightgrey">
  <img alt="Compatible with Git and OCI" src="https://img.shields.io/badge/compatible-Git%20%7C%20OCI%20v1.1%20%7C%20MCP-orange">
</p>

---

## The Thesis

Modern software engineering runs on six disconnected storage systems:

- **Git** tracks source files, one checkout at a time.
- **`actions/cache` / `sccache`** shuffle multi-gigabyte build artifacts over tarballs and object stores.
- **Docker / BuildKit** pack and unpack rootfs layers.
- **Submodules & ad-hoc scripts** fight to keep internal or secret folders out of public repositories.
- **Database snapshots** live in a separate lifecycle from code branches.
- **Parallel AI agents** collide on a single working tree with no guardrails or instant rollback.

Because every layer uses a different storage model, every handoff copies gigabytes, invalidates incremental `mtime`s, loses state when CI crashes, or risks leaking private code.

**Layr unifies all of them into a single copy-on-write state engine.** Source code, stacked access layers (public, internal Git-backed, and end-to-end encrypted private), build caches (`target/`, `out/`, `node_modules`), live databases (`PGDATA`), OCI rootfs images, and frozen CI crash environments live in one content-addressed store and clone in milliseconds. Developers and fleets of parallel AI agents work in isolated CoW workspaces with 1 ms rollback, warm caches, cryptographically attested checks, and direct P2P/cluster artifact streaming — **on top of standard Git, Cargo, Ninja, npm, and OCI registries with zero build-system rewrite.**

---

## Verified Performance

Measured on real workloads in Layr v2.2–v2.6:

| Workload | Baseline | Layr |
|---|---|---|
| **Mount ~23 GiB build tree** (warm / cold autoscaled node) | `40–90 s` tarball unpack | **`6 ms` warm / `350–500 ms` cold** |
| **In-cluster CI cache API cost** (same-AZ `peer://` hub) | Per-request S3 PUT/GET | **`$0`** (optional S3 cold tier) |
| **Freeze failing CI workspace** (`crash:<id>`, ~11 GiB / 8k files) | Lost on pod exit | **`~23 s`** reproducible snapshot |
| **`layr-cc` Direct Mode hit** (C++20 STL TU via `cc.sock`) | `128.7 ms` | **`9.2 ms`** (`14×` faster) |
| **Stat-indexed snapshot** (`layr snap --artifact`, 1,000 files) | `180.4 ms` | **`42.2 ms`** (`4.3×` faster) |
| **Workspace rollback / OCI manifest** | Rebuild / 100+ MB tar | **`~1 ms`** CoW / **`~2 KiB`** manifest |

---

## Install & 3-Minute Quickstart

```sh
curl -fsSL https://cloud.layr.ws/p/layr/install.sh | sh
```

The installer places `layr` alongside `layr-cc` on your `PATH`. Keep binaries up to date with `layr sys update`, download signed release tarballs from [GitHub Releases](https://github.com/ifdotpy/layr/releases), or build from source:

```sh
git clone https://github.com/ifdotpy/layr.git
cd layr && cargo build --release -p layr-cli
```

- **Linux (`x86_64` / `arm64`):** `LayrFS` over FUSE3 + `io_uring`; `ublk` (`io_uring`) or NBD for EROFS/ext4 on CI nodes. Works unprivileged out of the box (`user_allow_other` in `/etc/fuse.conf` for multi-user mounts).
- **macOS (Apple Silicon):** `LayrFS` (FSKit on macOS 27+) / APFS `clonefile` CoW. Zero root required; optional `layr-<version>.pkg` bundles the signed FSKit extension.

### First 3 Minutes

```sh
# 1. Start the unified local daemon (LayrFS + PeerServer :7420 + compiler cache)
layr daemon start --role local

# 2. Import an existing Git repository or lazily open a remote (peer://, git://, s3://)
layr new my-app --from-git ~/src/my-app

# 3. Fork an instant CoW workspace with warm build caches
layr fork fix-parser --mount target
cd ~/.layr/projects/my-app/lines/fix-parser

# 4. Edit, inspect stacked status + live overlap radar, snapshot, and run checks
$EDITOR src/parser.rs
layr status
layr snap -m "Fix parser edge case"
layr run --check test

# 5. Land atomically with compare-and-swap, push zero-leak to Git, and close
layr land --expect "$(layr git rev-parse main)"
layr push origin
layr close fix-parser
```

---

## How Layr Compares

Reaching millisecond, isolated multi-gigabyte state (build trees, dependencies, datasets, `PGDATA`) across local dev and ephemeral CI without rewriting your build system:

| Approach | Speed | Scale-to-Zero | Main Catch |
|---|---|---|---|
| **`actions/cache` / `sccache` + S3** | 40–90 s unpack | Yes | Slow archive I/O, S3 API bills |
| **Bazel / Buck2 + RBE** (`NativeLink`, `BuildBuddy`) | Sub-second | Yes | Full build-system rewrite |
| **ZFS / Btrfs** on stateful NVMe nodes | `<10 ms` CoW | **No** | 24/7 idle nodes, manual sync |
| **Nydus (Dragonfly)** + OCI registry | Sub-second EROFS | Yes | Image-focused, no per-job freeze/GC |
| **Network FS / Snapshots** (`FSx`, `EFS`, `JuiceFS`, `EBS FSR`) | Seconds / slow | Partial | High idle cost or small-file latency |
| **Managed CoW CI SaaS** (`Namespace`, `Depot`, `Blacksmith`) | Fast CoW | Managed | Minute markup, leaves your VPC |
| **Layr v2** (`PeerServer` + `layr-node` + `LayrFS`) | **`6 ms` / `350–500 ms`** | **Yes** | Self-hosted; keeps existing tools, `$0` S3 API |

---

## Four Primitives & Architecture

Instead of six disconnected tools, Layr models the engineering lifecycle with four primitives — plus **stacked `layer`s**, **Ed25519 `trust`**, a **unified `daemon`** (`local` / `peer` / `node`), and **native `mcp`**:

- **`layr fork`** — materialize any immutable state into an instant CoW workspace (branches, dirty lines, warm `--mount` caches, cross-pod `--from-state`, or `crash:<id>`).
- **`layr snap`** — freeze mutable state into CAS (`HEAD` commits, 1 ms `--checkpoint`, or `--artifact` as `tree`, `erofs`, `ext4`, `crash`, or `--push-oci`).
- **`layr run`** — execute and sign computation (`--check`, VFS-native `--memo` with `ENOENT` tracking, `--on <peer>`, `--sandbox`, `--bisect`, `--freeze-on-fail`).
- **`layr land` / `pull` / `push`** — integrate and sync with directional safety (CAS `land --expect`, `--speculative` queue, read-only `pull`, zero-leak `push` to `git://`, `peer://`, `s3://`).

```mermaid
flowchart TB
    subgraph CORE["Unified Content-Addressed Store (Zero Global Lock)"]
        CAS["ObjectPool: BLAKE3 Chunks + Canonical Git SHA-1 + XChaCha20-Poly1305 E2EE"]
        WAL["Per-Project SQLite WAL: DAGs, Stacked Layers, Op-Log, Attestations"]
    end

    subgraph LOCAL["Local Dev & Parallel AI Agent Fleets"]
        VFS["LayrFS: Linux FUSE3 io_uring / macOS FSKit & APFS CoW - Deterministic mtime, Write Globs, Overlap Radar, 1 ms Undo"]
        MCP["Native MCP Server (layr mcp serve)"]
    end

    subgraph COMPILE["Compiler & Action Cache Mesh"]
        CC["layr-cc Direct Mode - Local Compiler Socket + Async HTTP/2 Peer Write-Through"]
        MEMO["VFS-Native / seccomp Memoization - Read + ENOENT + readdir Tracing + Ed25519 Attestations"]
    end

    subgraph CLUSTER["Kubernetes & Ephemeral CI Node Daemon"]
        NODE["layr daemon --role node (ublk io_uring / NBD Fallback) - Shared-RO EROFS + OverlayFS + Cross-Tree LHS2 Hot-Set Prefetch"]
        HUB["In-Cluster PeerServer Hub (peer://) - OS Page-Cache Prewarm + Background GC + Zero Object-Store API Cost"]
        PODS["Cross-Pod build-once (--from-state) · Block-CoW PGDATA · containerd v2 Snapshotter · crash replay · Prometheus /metrics"]
    end

    subgraph BRIDGES["Zero-Leak External Bridges"]
        GIT["git:// Canonical Git SHA-1 + Zero-Leak Push Guard"]
        MESH["peer:// Ed25519/X25519 Mesh + Role Invites + Key Rotation"]
        CLOUD["s3:// & Layr Cloud Unlimited CAS + CDN + Check Runs"]
        OCI["oci:// Zero-Docker 2 KiB OCI v1.1 EROFS Manifests"]
    end

    CORE --> LOCAL
    CORE --> COMPILE
    CORE --> CLUSTER
    CORE <--> BRIDGES
```

---

## Real-World Workflows

### 1. Parallel AI Agent Fleets, Guardrails & Native MCP

Run ten AI coding agents in parallel on one machine without branch chaos, cache thrashing, or runaway edits. Every agent gets a CoW workspace with kernel-enforced write policies, live `O(dirty)` cross-workspace collision detection, 1 ms rollback, and native MCP tools:

```sh
# Fork isolated workspaces sharing one deduplicated object pool and warm target/
layr fork agent-auth --mount target --allow-write "crates/auth/**"
layr fork agent-ui   --mount target --no-private --allow-write "web/**"

# Live O(dirty) overlap radar flags files edited concurrently in other workspaces
layr status

# Save a 1 ms checkpoint before a risky refactor — or reverse any operation atomically
layr snap --checkpoint -m "before refactor"
layr undo --checkpoint 0
layr undo --log
layr undo
```

Expose Layr directly to Claude Code, Cursor, Windsurf, or custom orchestrators over stdio JSON-RPC 2.0:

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

Discover the available tools with `tools/list`. Start with `layr_status` and follow `next`. Use `layr_why` for the history and reviews behind a change. See [local checks and experiments](docs/workspace.md#local-run-inputs).

---

### 2. Stacked Public, Git-Backed Access (ADR-0009) & E2EE Private Layers

Project public open-source code (`main`), access-controlled internal directories backed by their own private Git repositories ([ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md)), and zero-knowledge encrypted secrets (`XChaCha20-Poly1305`) into **one unified working tree** — with independent DAGs, zero submodules, and strict zero-leak push guarantees:

```sh
# Mount an internal private Git repository cleanly into internal/**
layr layer create internal \
  --visibility git \
  --paths "internal/**" \
  --remote git@github.com:org/my-app-internal.git

# Add a zero-knowledge E2EE private layer that never touches a Git forge
layr layer create secrets \
  --visibility private \
  --paths ".env*,secrets/**"

# Snapshots stay strictly scoped per layer (cross-layer leaks are blocked by default)
layr snap --layer internal -m "Add internal billing hook"
layr snap --layer secrets  -m "Rotate staging credentials"

# Zero-leak push: origin (git://) receives ONLY canonical main Git commits
layr push origin
layr push origin --layer internal
layr push vault  --layer secrets
```

External contributors and `--no-private` agents still `layr pull` and build cleanly — Layr materializes only the layers they are authorized to read.

#### Git remotes in a line folder

New projects keep branches, tags and remotes in one `common.git` repository. Each line is a locked Git worktree with its own HEAD and index. Native Git tools follow the line's `.git` file. Older projects keep their separate `.git` directories.

Run `git remote -v` in any line to see the project's Git remotes. Tools that group folders by the `origin` URL see one project on every machine.

```sh
# A project remote with a Git URL is visible in every line
layr trust remote add --local origin git@github.com:org/my-app.git

# Or set only the origin URL, also for a project that moves between machines through a peer or Layr Cloud
layr sys config set git.origin git@github.com:org/my-app.git
layr sys config set git.origin ""   # remove the setting
```

- Only project remotes (`--local`) with a Git URL count. `peer://`, Layr Cloud, `s3://` and global remotes are left out.
- `git.origin` takes an `https://`, `ssh://` or `git://` URL, or `user@host:path`. It wins over a remote named `origin`.
- A URL with a password, or a name or URL that Git config must quote, is left out.
- Layr owns the `[remote "<name>"]` sections of the file. Every other section stays as it is.
- Each remote gets `pushurl = layr-push-disabled://use-layr-push`, so a plain `git push` stops with an error. A line folder also holds private-layer files, so publish with `layr push`, which applies the zero-leak layer checks.
- A line takes a change at its next Git sync (snap, merge, pull, undo). `layr trust remote add|remove --local` and `layr sys config set git.origin` update all lines of the project at once.

---

### 3. Compiler caching with `layr-cc`

The wrapper uses the local daemon only when its Layr version matches its own.
Otherwise it accesses the cache directly. The daemon keeps connections to paired
peers open across compiler invocations. See [updating the daemon](docs/workspace.md#updating-the-local-daemon).

```sh
# 1. Start the local daemon (serves LayrFS + PeerServer :7420 + compiler cache)
layr daemon start --role local

# 2. Wrap C/C++ builds directly — no build-system changes
CC="layr-cc clang" CXX="layr-cc clang++" ninja -C build

# 3. Inspect Direct Mode and peer cache hit ratios
layr sys stats
```

Build a zero-config Ed25519/X25519 mesh with role-scoped one-time invites and cryptographic revocation:

```sh
# On your build box: create a contributor invite (read,write — never shares layer:* by default)
layr trust invite --role contributor

# On a teammate's laptop or CI runner: join the mesh
layr trust join 10.0.1.42:7420 <INVITE_CODE>

# Revoke a peer immediately and rotate E2EE private layer keys in one step
layr trust revoke <PEER_ID> --all --rotate-layer secrets
```

---

### 4. Ephemeral Kubernetes CI: In-Cluster `PeerServer`, `ublk` EROFS, Cross-Tree `LHS2` Prefetch & `crash:<id>`

Run one stateful `PeerServer` hub (`peer://`) in your cluster plus `layr daemon --role node` as a DaemonSet on ephemeral autoscaled worker nodes. You get local ZFS-class copy-on-write speed on scale-to-zero nodes, across any language or artifact tree (`target/`, `build/`, `node_modules/`, `.venv/`, ML weights, `PGDATA`), without paying per-request object-store fees on PR traffic:

```sh
# 1. In-cluster peer hub (persistent volume + background OS page-cache prewarm + automatic GC)
layr daemon start \
  --role peer \
  --listen 0.0.0.0:7420 \
  --prewarm-pool \
  --gc-interval-secs 120 \
  --keep-cache-entries 3 \
  --gc-grace-secs 1800

# 2. Ephemeral CI worker node daemon (streams chunks over in-cluster peer://, optional S3 cold tier)
layr daemon start \
  --role node \
  --block-backend auto \
  --snapshotter \
  --peer peer://layr-cache.layr-system.svc.cluster.local:7420 \
  --mem-cache-mb 2048 \
  --metrics-listen 0.0.0.0:9108
```

- **`ublk` (`io_uring`) + NBD fallback (`--block-backend auto`):** Mounts shared read-only EROFS caches and block-CoW `ext4` (`PGDATA`) volumes into pods in single-digit milliseconds (`6 ms` warm / `350–500 ms` cold node for ~23 GiB trees), with an isolated writable `overlayfs` upperdir per job.
- **Cross-tree `LHS2` hot-set prefetch (v2.6.2):** Records accessed file paths during real builds and prefetches hot chunks across different commits and branches on first-wave PR runs — stack-agnostic across Cargo, CMake/Ninja, Node, Python/PyTorch, and Go.
- **Untouched copy-up filtering & cached NVMe health (v2.6.0):** Skips unmodified overlayfs metadata copy-ups during `freeze` and keeps node readiness checks O(1) under heavy I/O.
- **Cross-pod `build-once` (`--from-state`):** Compile or prepare state once, freeze it into a `state_id`, and stack it as the top read-only lowerdir across parallel test pods in milliseconds instead of repeating work in every pod:

```sh
# Builder pod: publish verified build cache tree for fan-out runners
layr snap --artifact target --format tree --workspace "$GITHUB_WORKSPACE"

# Fan-out test pods: stream warm build cache tree directly into the checkout
layr cache fetch-warm target --remote "$LAYR_REMOTE_URL" --workspace "$GITHUB_WORKSPACE"
```

- **Instant `crash:<id>` teleport:** Freeze any failing CI run (code + dirty files + build state — e.g. ~11 GiB / 8,000 files in ~23 s) into a signed snapshot and fork the exact failing filesystem onto your laptop:

```sh
# In CI: freeze the exact workspace state automatically on non-zero exit
layr run --check e2e --freeze-on-fail
# -> crash:0195a3f0-...

# On your laptop: fork the exact failing state and debug locally
layr fork debug-e2e --from crash:0195a3f0-... --remote peer://ci-node:7420
```

---

### 5. VFS-Native Sound Memoization & Zero-Docker OCI Images

**Never re-run an unchanged test suite — safely.** `layr run --memo` traces every file read, `ENOENT` negative lookup, and `readdir` through Layr's VFS (with `seccomp` fallback on Linux) with zero `ptrace` overhead, and signs passing results with your Ed25519 peer key:

```sh
# First run executes & records exact VFS read/ENOENT dependencies + Ed25519 attestation
layr run --memo unit-tests -- cargo test --workspace

# Subsequent runs with identical observed inputs return instantaneously (locally or via peer)
layr run --memo unit-tests -- cargo test --workspace
```

**Publish OCI images without Docker.** Pack any rootfs into a content-addressed EROFS image and publish a 2 KiB OCI v1.1 manifest that Layr's `containerd` v2 proxy snapshotter streams on demand:

```sh
layr snap --artifact ./rootfs --format erofs \
  --push-oci oci://registry.example.com/acme/api:v2.5 \
  --entrypoint /usr/local/bin/api \
  --arch arm64
```

---

### 6. Drop-In CI & Kubernetes Adoption

Stop maintaining hundreds of lines of ad-hoc cache shell scripts. Use the official integrations in this repository:

**GitHub Actions** ([`integrations/github-action/`](integrations/github-action/README.md)):

```yaml
- uses: ifdotpy/layr/integrations/github-action@v2.22.0
  with:
    project: my-app
    # Prefer in-cluster same-AZ peer:// to avoid per-request object-store PUT/GET fees.
    # Add `s3: s3://...` only if you want an optional cold-tier backup.
    remote: peer://layr-cache.layr-system.svc.cluster.local:7420
    mount: target
    enable-cc: "true"
```

**Kubernetes Helm Chart** ([`integrations/helm/layr-node/`](integrations/helm/layr-node/README.md)):

```sh
helm install layr-node ./integrations/helm/layr-node \
  --namespace layr-system --create-namespace \
  --set peerHub.enabled=true \
  --set peerHub.prewarmPool=true \
  --set peerHub.keepCacheEntries=3 \
  --set node.blockBackend=auto \
  --set node.snapshotter.enabled=true \
  --set node.metrics.enabled=true
```

Scrape ready-to-use Prometheus metrics from `PeerServer` (`:7420/metrics`) and `layr-node` (`:9108/metrics`) for cache hit ratios, `layr-cc` latency, hot-set prefetch efficiency, active pod mounts, and NVMe pool occupancy.

---

## Unified CLI Surface

Focused core verbs plus the `git` bridge and `mcp` server:

| Group | Command | Purpose |
|---|---|---|
| **Workspaces & State** | `layr new` | Create a project or lazily open a remote (`peer://`, `git://`, `s3://`) |
| | `layr fork` | Open an instant CoW workspace (code + layers + warm caches, `--from-state`, or `crash:<id>`) |
| | `layr close` | Close and remove a local workspace (or unmount a node pod with `--pod-id`) |
| | `layr snap` | Snapshot code (`-m`), 1 ms `--checkpoint`, or binary `--artifact` (`tree`, `erofs`, `ext4`, `crash`, `--push-oci`) |
| | `layr status` | Working copy status, stacked layers, and live `O(dirty)` overlap radar |
| | `layr diff` | Unified diff of working copy or between revisions |
| | `layr log` | Commit history with revsets (`@`, `main..@`, `conflicts()`, `author(x)`) |
| | `layr why` | Line/file provenance, review verdicts, check attestations, and rejection reasons |
| | `layr undo` | Atomically undo operations (`--log`), or roll back `--checkpoint <epoch>` |
| **Compute** | `layr run` | Run checks/commands (`--check`, `--memo`, `--on <peer>`, `--freeze-on-fail`, `--bisect`, `--sandbox`, `--timeout`) |
| **Stacked Layers** | `layr layer` | Manage `public`, Git-backed (`--visibility git`), and E2EE `private` layers |
| **Delivery & Review** | `layr review` | Signed changes & verdicts (`open`, `ls`, `show`, `approve`, `request-changes`, `comment`, `attach`) |
| | `layr land` | Land into a target branch with `--expect` CAS, `--queue`, `--speculative`, and `--peers` |
| | `layr release` | Attach signed artifacts to a tag or publish directly to Layr Cloud (`--public-url`) |
| **Network** | `layr pull` | Read-only sync inward from `peer://`, `s3://`, or `git://` (never writes outward) |
| | `layr push` | Explicit publish outward (`git://` zero-leak + `--expect`, `peer://`, `s3://`) |
| **Trust & Operations** | `layr trust` | Peer identity & mesh (`id`, `invite`, `pair`, `join`, `peers`, `grant`, `revoke`, `gate`, `remote`) |
| | `layr daemon` | Unified background daemon (`start --role local\|peer\|node`, `stop`, `status`) |
| | `layr sys` | Maintenance & diagnostics (`gc`, `sweep`, `archive`, `restore`, `migrate-git`, `stats`, `doctor`, `config`, `update`, `version`, `watch`) |
| | `layr git` | Git compatibility bridge & plumbing (`fsmonitor`, `rev-parse`, `show`, `blame`, `ref`, `tag`, `stash`, `rebase`, `cherry-pick`, `revert`) |
| | `layr mcp` | Native Model Context Protocol stdio JSON-RPC 2.0 server (`layr mcp serve`) |

> **100% backwards-compatible aliases:** All legacy v2 commands (`commit`, `line`, `merge`, `cache`, `peer`, `host`, `node`, `debug`, `init`, `clone`, `fetch`, `remote`, `change`, `queue`, `protect`, `bisect`, `doctor`, `gc`, `update`, `watch`, `show`, `blame`, `ref`, `tag`, `stash`, `rebase`, `cherry-pick`, `revert`, `op`, `checkpoint`) remain supported as hidden CLI aliases so existing scripts and CI pipelines continue to work unchanged.

---

## Architecture, Crates & ADRs

Layr lives in [`crates/`](crates) as a modular Rust workspace (`layr-objects`, `layr-core`, `layr-vfs-core`, `layr-vfs-fuse`, `layr-vfs-fskit`, `layr-cache`, `layr-run`, `layr-collab`, `layr-net`, `layr-node`, `layr-cli`). Every canonical public commit preserves exact Git SHA-1 identity while sharing one lock-free `ObjectPool` (`~/.layr/objects`) and per-project SQLite WAL metadata.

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

Browse the complete [ADR Index](docs/adr/README.md) for invariants and design trade-offs.

---

## Layr Cloud

[Layr Cloud](https://cloud.layr.ws/) accelerates teams without replacing your Git forge ([ADR-0009](docs/adr/0009-git-backed-access-layers-and-cloud-accelerator.md)):

- Unlimited content-addressed build caches (`layr snap --artifact`, `layr-cc`, `layr run --memo`) over HTTP/2 + S3/CDN;
- Zero-knowledge storage and Ed25519 peer sync for E2EE `private` layers;
- Warm Spot/local runners executing `layr run --sandbox` and reporting native GitHub Check Runs;
- Signed release hosting (`/p/<project>/install.sh`, `layr sys update`).

Each Cloud project has its own remote URL. Add it per project, because a URL that names another project is refused:
`layr trust remote add --local cloud https://cloud.layr.ws/v2/p/<project>`.

## Contributing

```sh
cargo nextest run --workspace
```

Agents and contributors: see [AGENTS.md](AGENTS.md).

Repository: [https://github.com/ifdotpy/layr](https://github.com/ifdotpy/layr)

## License

[MIT](LICENSE)
