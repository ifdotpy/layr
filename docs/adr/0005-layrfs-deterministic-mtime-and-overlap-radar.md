# ADR-0005: Cross-Platform `LayrFS`, Deterministic `mtime`, and `O(1)` Overlap Radar

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Running 10+ concurrent agents on a Chromium-scale monorepo (400k+ files) on a 2 TB workstation makes physical file checkouts unworkable:

1. **Disk and checkout latency:** Materializing 10 copies of a multi-gigabyte repository wastes disk space and takes minutes per branch.
2. **Status and search latency:** Scanning 400k files with `stat()` on every `status` or cross-branch overlap check takes tens of seconds.
3. **`mtime`-induced rebuilds:** Even when a build system uses purely relative paths (such as Chromium GN/Ninja with `-ffile-compilation-dir=.` and zero absolute checkout paths in `build.ninja`, `toolchain.ninja`, or `.ninja_deps`), checking out source files into a new directory assigns `mtime = now`, fooling `ninja`, `make`, `cargo`, and `tsc` into recompiling tens of thousands of unchanged files.
4. **Tool compatibility:** IDEs (VS Code, Cursor, T3 Code), `rg`, `fd`, `git`, `cargo`, and `ninja` all expect standard POSIX/Win32 directories and a working `.git/` directory.

## Decision

### 1. Platform-Independent `layr-vfs-core` + Thin OS Adapters

Every local `Line` is served by **LayrFS**, structured with a strict architectural boundary:

- **`layr-vfs-core` (shared across all platforms):** Owns 100% of VFS semantics:
  - Stacking the active `Layer` trees (`main`, `private`, …) in order, with transparent on-demand decryption of authorized private layers.
  - Copy-on-write upper dirty directory per `Line` (`O(1)` tracking of modified, created, and deleted paths).
  - Projecting warm mutable `Cache` directories (`target/`, `out/`, `node_modules/`) via OS reflink (`clonefile` / `FICLONE` / ReFS).
  - Serving a **virtual `.git/` directory** (`HEAD`, `refs`, and packed objects synthesized directly from `~/.layr/objects/` at zero disk duplication across 10 lines), always projecting `Layer("main")` exclusively (`ADR-0003`).
  - Computing deterministic `mtime` values and maintaining the live overlap index.
- **Thin OS adapters (~10–12 VFS operations: `lookup`, `readdir`, `read`, `write_cow`, `create`, `rename`, `unlink`, `stat`, `readlink`):**
  - **macOS:** Apple **FSKit** (`LayrFS.appex`). Packaging and build scripts must always isolate `DerivedData` and unregister build-folder bundles from LaunchServices so developer builds never shadow the installed system extension.
  - **Linux (including WSL2):** **FUSE**.
  - **Windows:** **ProjFS** (Projected File System).
  - **Restricted container fallback:** Reflink checkout into an ordinary directory when no VFS driver is permitted.

Because `LayrFS` holds tree metadata in memory, standard tools (`rg`, `fd`, `git`, `cargo`, `ninja`) operate directly at full speed without custom wrapper commands or auxiliary search daemons.

### 2. Deterministic `mtime` Invariant

To enable 10+ parallel incremental builds across separate `Line` folders without modifying build systems:

- Every **unmodified** file served from a read-only `Layer` tree reports a **deterministic `mtime`** strictly `<=` the timestamp recorded when the attached warm `Cache` was produced (for example, the commit timestamp or stored build-baseline timestamp).
- Only files actually **created or modified** in the `Line`'s upper dirty layer receive the real current wall-clock `mtime`.
- Consequently, when an agent opens a new `Line` with a reflinked `out/` or `target/` and edits a single source file, `ninja` / `make` / `cargo` immediately sees 39,999 unchanged files with `mtime <= build_log` (`no work to do` in milliseconds) and recompiles **only** the edited file and its dependents.

### 3. `O(1)` Live Overlap Radar

Because `LayrFS` intercepts all writes into every mounted `Line`'s upper dirty layer, `layr-vfs-core` maintains an in-memory and WAL-backed dirty-path set for every active local `Line`:

- `layr status` checks overlaps in **`O(dirty_files_in_this_line)`** (`< 5 ms`), immediately warning when another active local agent is currently editing the same file(s) (`warning: src/foo.rs is also modified in line agent-3`).
- Layr deliberately avoids mandatory path locks or explicit claim ceremonies; instant visibility into live overlaps provides coordination without adding process friction.

## Consequences

- Creating a new `Line` on a Chromium-scale repository takes `< 1 s` and consumes ~0 bytes for source files and `.git/`.
- 10 parallel agents can run incremental Chromium/Ninja and Rust/Cargo builds concurrently in separate lines on a single Mac Studio without path-binding every build to one shared folder.
- Cross-platform maintenance stays bounded because OS-specific code is confined strictly to thin VFS adapters.

## Rejected Alternatives

- **Custom wrapper tools (`rg`/`find` shims) and a separate tree-index daemon:** Breaks IDE and compiler compatibility and duplicates OS filesystem semantics outside the VFS.
- **Scanning all branches/lines on every `status` call to compute overlaps:** Degrades to tens of seconds under large line counts and stalls concurrent agents.
- **Mandatory file locking / explicit path claims:** Adds coordination overhead and stale-lock recovery failure modes for autonomous agents.
