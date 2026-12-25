# ADR-0002: Content-Addressed Storage, Per-Project WAL State, and Daemonless Concurrency

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

On a 2 TB workstation running 10+ concurrent agents across multiple large repositories (such as an application monorepo and a Chromium fork), storage and concurrency must satisfy four simultaneous constraints:

1. **Aggressive deduplication across lines and projects:** Source files, vendored dependencies, and gigabyte build outputs share vast amounts of identical bytes across branches and repositories.
2. **Isolation between projects:** Corrupting, locking, or deleting one project must never stall or endanger another project on the same machine.
3. **High-concurrency responsiveness:** 10 agents invoking `status`, `diff`, `commit`, `fetch`, and `run` concurrently must never block behind one slow command.
4. **Minimal operational footprint:** Users should not have to manage a heavy mandatory database daemon, privileged root helpers, or fragile filesystem-specific snapshot formats to run basic VCS commands.

## Decision

### 1. Shared Lock-Free Content-Addressed Object Pool

All immutable content (file chunks, directory trees, commit objects, encrypted layer blobs, build cache trees, and signed attachment blobs) is stored in a single content-addressed object pool under `~/.layr/objects/`:

- Objects are chunked, content-addressed by cryptographic hash, and compressed with `zstd`.
- Writes are atomic (write-to-temp + rename) and **lock-free**; concurrent readers and writers across projects never contend on a global object lock.
- Cross-project deduplication is automatic, and garbage collection sweeps unreferenced chunks by consulting the live roots of all registered projects.
- Host filesystem features are **never** a storage format. Copy-on-write reflinks (`clonefile` on APFS, `FICLONE` on btrfs/XFS, `FSCTL_DUPLICATE_EXTENTS` on ReFS) are strictly an optional ~100-line acceleration helper for materializing mutable directories.

### 2. Isolated Per-Project Metadata in SQLite WAL

Each project owns an independent SQLite database in Write-Ahead Logging (`WAL`) mode:

```text
~/.layr/
├── config.toml                  # Peer identity, remotes & local policies, defaults
├── objects/                     # Shared immutable lock-free content-addressed pool
└── projects/
    ├── <project-a>/
    │   ├── meta.sqlite          # WAL DB: layers, commits, refs, lines, cache index, changes, attachments, op log
    │   └── lines/               # Default mount location for local Line workspaces
    └── <project-b>/
        ├── meta.sqlite          # Completely independent DB and lock domain
        └── lines/
```

**Millisecond-Transaction Invariant:** Every SQLite transaction is strictly bounded to pure metadata reads or writes (target duration: `< 10 ms`). No command may ever hold a database lock while scanning a directory tree, hashing files, compiling code, or performing network I/O. Long operations prepare immutable objects into `~/.layr/objects/` lock-free and commit their metadata pointers in a single short compare-and-swap transaction.

**Per-line workspace locks:** Writes to one line's working tree and `.git/` happen under that line's own advisory file lock (`projects/<project>/locks/line-<hash>.lock`). There is no project-wide lock, so commands on different lines run in parallel. A command that changes refs every line mirrors (`push`, `fetch`, `land`, `close`, a snap on `main`) does not wait for a busy sibling. It queues the update under `locks/line-<hash>.refs/`, and the lock holder applies the queue before it releases the lock. The next holder applies a queue that a crashed holder left. A queued request names refs, not values, so the holder writes the current SQLite values. Large cache writes, such as the stat cache, are split into short transactions.

### 3. Daemonless CLI + Minimal OS Host (`layr-host`)

- **Daemonless by default:** All ordinary CLI commands (`status`, `diff`, `log`, `commit`, `rebase`, `merge`, `push`, `pull`, `cache`, `queue`, `undo`) operate directly against `meta.sqlite` (WAL + `busy_timeout`) and `~/.layr/objects/`. No central RPC daemon is required.
- **Thin auto-spawned `layr-host`:** A single lightweight host process is started automatically on demand strictly for responsibilities that the operating system physically requires to outlive a CLI invocation:
  1. Serving virtual filesystem mounts (`LayrFS` via FSKit, FUSE, or ProjFS; `ADR-0005`).
  2. Optionally listening for incoming LAN peer requests when enabled (`layr peer serve`; `ADR-0008`).

## Consequences

- Deleting a project removes `~/.layr/projects/<project>` cleanly; `layr gc` reclaims unreferenced chunks from `~/.layr/objects/`.
- Storage portability across macOS, Linux, WSL2, and Windows is guaranteed because the storage engine depends only on POSIX/Win32 files and SQLite.
- Concurrent agents never experience multi-second lock stalls from a neighbor running `status`, `fetch`, or `build`.

## Rejected Alternatives

- **OS-filesystem-native snapshots (`btrfs` subvolumes / APFS snapshots / `overlayfs`):** Non-portable to Windows, brittle under container/privilege boundaries, and forces multiple incompatible storage backends.
- **Single global SQLite database for all projects:** Couples project lifetimes and increases write contention across unrelated repositories.
- **Mandatory central daemon for all CLI commands:** Adds lifecycle failure modes, socket permission friction, and an unnecessary single point of failure when SQLite WAL + lock-free objects already handle concurrency cleanly.
