# ADR-0005: Cross-Platform `LayrFS`, Deterministic `mtime`, and `O(1)` Overlap Radar

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Running 10+ concurrent agents on a Chromium-scale monorepo (400k+ files) on a 2 TB workstation makes physical file checkouts unworkable:

1. **Disk and checkout latency:** Materializing 10 copies of a multi-gigabyte repository wastes disk space and takes minutes per branch.
2. **Status and search latency:** Scanning 400k files with `stat()` or running `FSEvents`/`inotify` watchers across 10 workspaces consumes gigabytes of RAM and tens of seconds per query.
3. **`mtime`-induced rebuilds:** Even when a build system uses purely relative paths (such as Chromium GN/Ninja with `-ffile-compilation-dir=.` and zero absolute checkout paths in `build.ninja`, `toolchain.ninja`, or `.ninja_deps`), checking out source files into a new directory assigns `mtime = now`, fooling `ninja`, `make`, `cargo`, and `tsc` into recompiling tens of thousands of unchanged files.
4. **Native build and tool performance:** Compilers, linkers, and `git` require zero-overhead writes, `mmap`, hardlinks, and native filesystem speed inside build output and `.git` directories, while source trees benefit from zero-copy virtual mounts.

## Decision

### 1. Platform-Independent `layr-vfs-core` + Thin OS Adapters

Every local `Line` is served by **LayrFS**, structured with a strict architectural boundary:

- **`layr-vfs-core` (shared Rust core across all platforms):** Owns 100% of VFS semantics:
  - Process-wide `Arc`-shared immutable `TreeCache` so 10+ concurrent lines share one in-memory tree representation rather than duplicating 400k nodes per line.
  - Generational inode slab with true per-inode `nlookup: AtomicU64` refcounting, per-inode locks/atomics (zero global stats or overlay locks on hot read/write paths), bounded LRU file-descriptor cache, and `O(1)` append-only binary metadata journal.
  - Stacking the active `Layer` trees (`main`, `private`, …) in order, with transparent on-demand decryption of authorized private layers.
  - Stable directory enumeration cursors that never skip entries during concurrent `unlink` / `rm -rf`, and `st_nlink = 1` on merged directories so `find`/`fts` leaf-optimization never skips lower subtrees.
  - Computing deterministic `mtime` values, maintaining `O(dirty)` change sets, and performing transparent read-through blob fetches.
- **Thin OS adapters (~10–12 VFS operations: `lookup`, `readdir`, `read`, `write_cow`, `create`, `rename`, `unlink`, `stat`, `readlink`):**
  - **macOS (FSKit):** Thin Swift FSKit shim (`LayrFS.appex`) calling the embedded Rust `layr-vfs-core` static library over a C ABI. Uses **one FSKit volume per project** exposing `lines/*` and `runs/*` as subdirectories of a single mount (`< 1 ms` line creation/fork/run, zero per-line OS mount/unmount stalls, shared `TreeCache`). Packaging scripts always isolate `DerivedData` and unregister build-folder bundles from LaunchServices.
  - **Linux / WSL2 (FUSE):** One FUSE mount per line inside a shared unprivileged `layr-host` hub (`~8 ms` mount, isolated kernel cache and per-run mount namespaces), running **FUSE-over-`io_uring`** (with bounded `PAYLOAD` validation, clean fallback to `/dev/fuse` when `fuse.enable_uring=0`, and per-session `eventfd` shutdown wakeups instead of process-wide signals). Every open pays a `FUSE_OPEN`/`FUSE_RELEASE` roundtrip, which picks the handle's cache mode: read-only handles keep the kernel page cache, and writable handles use `FOPEN_DIRECT_IO` so bytes the core refuses or cuts short never reach it. Programs still map those files through `FUSE_DIRECT_IO_ALLOW_MMAP` (Linux 6.6). A kernel without it gets no live line: the mount fails with that reason, and a native checkout (`layr line new <name> --attach <dir>`) serves the line instead.
  - **Windows (ProjFS):** Thin ProjFS adapter over `layr-vfs-core`.
  - **Restricted container fallback:** Reflink checkout into an ordinary directory when no VFS driver is permitted.

### 2. Native Reflink + Symlink Projection for `Cache` and `.git/`

Source trees (`main`, `private`) are served through `LayrFS`, while heavy write-intensive directories and Git control files stay on the **native host filesystem** for 0% I/O overhead:

- **`Cache` folders (`target/`, `out/`, `node_modules/`):** Materialized on the native host filesystem via OS reflink (`clonefile` / `FICLONE` / ReFS) under the line's native cache root and exposed inside the `Line` via managed symlinks (`ADR-0006`). Compilers, linkers, and `node` achieve full native APFS/btrfs/NTFS throughput, `mmap`, and `clonefile` support with zero FSKit/FUSE write roundtrips.
- **`.git/` compatibility:** Each `Line` exposes a native `.git/` folder (via managed symlink) containing `HEAD`, refs, split index (`core.splitIndex`, `core.checkStat=minimal`), and `objects/info/alternates` pointing at the project's shared canonical Git object/pack store (`Layer("main")` only, zero bytes duplicated across 10 lines, native `mmap` for `git` packs, zero private-layer leakage).

### 3. Deterministic `mtime` Invariant

To enable 10+ parallel incremental builds across separate `Line` folders without modifying build systems:

- Every **unmodified** file served from a read-only `Layer` tree reports a **deterministic `mtime`** strictly `<=` the timestamp recorded when the attached warm `Cache` was produced.
- Only files actually **created or modified** in the `Line`'s upper dirty layer receive the real current wall-clock `mtime` (nanosecond precision, never forced forward by a whole second; build tools comparing only whole seconds or milliseconds must handle same-second edits as on a native filesystem).
- Consequently, when an agent opens a new `Line` with a reflinked `out/` or `target/` and edits a single source file, `ninja` / `make` / `cargo` immediately sees 39,999 unchanged files with `mtime <= build_log` (`no work to do` in milliseconds) and recompiles **only** the edited file and its dependents.

### 4. 1-Millisecond FS Checkpoints (Upper-Layer Epochs)

Each `Line`'s upper dirty layer supports stacked immutable **epochs** (`upper_0 → upper_1 → …`):

- Freezing the current upper epoch read-only and opening a fresh empty upper epoch on top takes **`< 1 ms`** with zero file copies.
- Powers both instant mid-task workspace checkpoints (`layr checkpoint` / `rollback`, recovering even from accidental `rm -rf`) and `< 1 ms` copy-on-write `layr line fork <src> <dst>` (`ADR-0004`).

### 5. Transparent Read-Through Streaming (`LAN` / `S3`)

When `LayrFS` serves a `read()` for an object not yet present in `~/.layr/objects/`, `layr-vfs-core` transparently fetches it through the configured `Remote` cascade (`ADR-0008`, preferring LAN peers at `1–5 ms` RTT) with directory-level prefetch and caches it locally:

- Opening a `Line` on any historical commit or a fresh build from a neighboring workstation starts in `< 50 ms` without pre-fetching gigabytes of unused files.

### 6. `O(dirty)` Live Overlap Radar and Built-in `git fsmonitor`

Because `LayrFS` intercepts all mutations to every mounted `Line`'s upper layer, `layr-vfs-core` maintains an exact `dirty_inodes` set per active local `Line`:

- **`layr status` overlap radar** runs in `O(dirty_files_in_this_line)` (`< 5 ms`), immediately warning when another active local agent is modifying the same file(s) — without branch scans or mandatory path-locking ceremonies.
- **Built-in `git fsmonitor` v2 hook** answers Git directly from `dirty_inodes` in `< 1 ms` (outperforming native Git and eliminating `FSEvents`/`inotify` watcher limits on 400k-file trees), and provides exact dirty-file invalidation for `layr watch`.

## Consequences

- Creating, forking, or checkpointing a `Line` on a Chromium-scale repository completes in milliseconds and consumes ~0 bytes for source trees and `.git/` packs.
- 10 parallel agents run incremental Chromium/Ninja and Rust/Cargo builds concurrently on one workstation at native compile speed.
- Eliminating global locks, eager 400k-node index walks, and shadow tree clones cuts multi-line memory footprint by an order of magnitude.

## Rejected Alternatives

- **Serving `target/`/`out/` writes through FSKit/FUSE:** Incurs millisecond-scale per-file write roundtrips and disables `clonefile` inside build directories; native reflink + managed symlink preserves 100% native compiler/linker throughput.
- **Linux `FUSE_PASSTHROUGH` for source trees:** Requires `CAP_SYS_ADMIN`, while `layr-host` mounts unprivileged, and hands reads and writes to a backing file the kernel owns, while the core must see each write to copy files up, keep epochs and record each change in the journal before it applies. Its cost was measured as >5× slower on 100k-file `rg` walks than `--no-open --uring`; that baseline skipped `FUSE_OPEN`, which current mounts pay on every open (see § 1), so the figure is historical.
- **Custom `rg`/`find` wrapper shims and separate tree-index daemons:** Breaks IDE compatibility and duplicates filesystem semantics outside the VFS.
- **Global `SIGUSR2` interruption or shadow-tree cloning on every `status`/`save`:** Introduces cross-line `EINTR` failures and duplicates hundreds of thousands of inodes per line.
