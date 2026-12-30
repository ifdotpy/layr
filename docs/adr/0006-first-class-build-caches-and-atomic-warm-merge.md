# ADR-0006: First-Class Build Caches and Atomic Merge-with-Warm-Cache

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

In AI-assisted development of large native monorepos, source code can be generated in seconds while cold compilation of Rust workspaces or Chromium trees takes tens of minutes to hours. Build outputs (`target/`, `out/`, `node_modules/`) are therefore **precious first-class engineering assets**, often more expensive to regenerate than the source changes themselves.

Traditional per-file compiler caches (`sccache`) optimize single-file `.o` reuse, but they break intra-crate incremental compilation (`CARGO_INCREMENTAL=1`), cannot cache linker/dependency graphs (`.ninja_deps`, `.rmeta`, `query-cache.bin`, `node_modules`), and add wrapper overhead on every compiler invocation. Meanwhile, modeling build outputs as ordinary source layers conflates two incompatible data structures: a universal commit DAG versus a platform-keyed derived memoization table.

## Decision

### 1. `Cache` as a Distinct First-Class Concept

Build caches are modeled as a dedicated first-class concept **`Cache`**, sharing the same `~/.layr/objects/` content-addressed chunk pool, project `meta.sqlite`, and `LayrFS` projection engine as source `Layer`s, but with their own clean algebra:

- **Indexing:** Keyed by **`(commit_id, os, arch, toolchain_fingerprint) → cache_tree_id`** — a single commit naturally carries warm caches for macOS arm64, Linux x86_64, and Linux arm64 simultaneously without mutating the commit or polluting source history.
- **Propagation (`inherit-warm`):** Binary build artifacts are never 3-way merged or rebased. When a `Line` or `Run` opens at a commit that has no exact cache match, it inherits the nearest warm ancestor's cache tree and builds only the delta.
- **Retention:** Governed by explicit per-project LRU budgets (`history` count and disk `limit`), plus explicit `layr cache clean`. The Cargo adapter sweep was removed: it found nothing to prune in Cargo 1.100+ layouts and was unsafe on mixed ones.
- **Lazy synchronization:** Caches never block `layr push` of source code. Warm caches replicate asynchronously according to each remote's local policy (`ADR-0008`).

### 2. Content-Addressed Filesystem Trees as the Primary Cache Mechanism

The primary caching layer (delivering the vast majority of build-speed gains) stores **whole build directories (`target/`, `out/`, `node_modules/`) as content-addressed trees in `~/.layr/objects/`**:

- Chunk-level deduplication ensures that incremental changes between branches store and transfer only the changed megabytes, even for 20 GB build trees.
- Non-relocatable per-session `incremental/` directories inside Cargo profiles are omitted when saving a cache tree (since `rustc` tracks `working_dir` and discards them when restored at a different line path); local forks via reflink still carry them natively, and crate/unit artifacts (`.rmeta`, `.rlib`, `.fingerprint`, build scripts) remain cached.
- Opening a `Line` or `Run` materializes each warm tree directly onto the **native host filesystem** via fast OS reflink (`clonefile` / `FICLONE` / ReFS) and links it into the `LayrFS` line via a managed symlink (`ADR-0005`), taking `< 1 s` at ~0 extra disk bytes until modified while giving compilers, linkers, and `node` 100% native filesystem I/O, `mmap`, and `clonefile` speed with zero FSKit/FUSE write roundtrips.
- Combined with `LayrFS`'s deterministic `mtime` (`ADR-0005`), build systems that use relative paths (such as Chromium GN/Ninja and `node_modules`) run incrementally with zero path rewriting.
- For build systems that embed absolute checkout paths (such as Cargo `dep-info` and fingerprints), lightweight **relocation adapters** rewrite paths in milliseconds upon workspace open; if an adapter probe cannot relocate safely, Layr degrades cleanly to a cold build with a single diagnostic rather than corrupting the build.

### 3. Atomic Merge-with-Warm-Cache Invariant

Protected target refs (such as `main`) enforce an **Atomic Merge-with-Warm-Cache** invariant through the merge queue (`ADR-0007`):

1. The merge queue runs verification builds/tests on the merge candidate inside a clean `Run` workspace.
2. Only when verification succeeds does `main` advance — **atomically together with the newly produced warm `Cache` tree** attached to the merged commit.
3. Every commit landing on `main` therefore arrives pre-compiled; all 10 parallel agents creating new lines or rebasing onto `main` immediately inherit a warm build with zero redundant recompilation.

### 4. Unified Domain for Optional Action and Test Caches

Key-value caches that are not directory trees — specifically an optional C/C++ compiler action cache (`layr-cc`, useful for cold C++/Chromium builds or toolchain transitions) and memoized command results (`layr run --memo`, which replaced the unsound `layr cache retest`) — belong to the same **`Cache`** domain, with different local storage:

- `layr-cc` stores each output in the object store with a row in the project's `action_cache` table, so it shares the disk budget, `layr cache stats|gc` and the remote sync transport with the tree caches.
- `run --memo` keeps its index and signed attestations as files under `LAYR_HOME/memo_cache`; project cache stats and eviction do not count them. A configured peer can share them through the action-cache transport.
- Because warm tree caches with `CARGO_INCREMENTAL=1` outperform compiler wrappers for Rust, `layr-cc` is scoped strictly as an optional C/C++ cold-build accelerator and never dictates core VCS architecture.

## Consequences

- Incremental builds in freshly created agent lines complete in seconds (`CARGO_INCREMENTAL=1` and Ninja `.ninja_deps` remain intact).
- All cache surfaces (`target/`, `out/`, `node_modules/`, `layr-cc`, `run --memo`) live under one coherent `Cache` concept instead of splitting across unrelated subsystems.
- Source `Layer`s stay mathematically pure with zero build-system flags or LRU eviction risks.

## Rejected Alternatives

- **Treating build caches as source `Layer`s:** Forces incompatible flags (platform scoping, LRU eviction, relocation adapters, no 3-way merge, lazy sync) onto `Layer`, and risks accidental eviction of source secrets.
- **Relying primarily on per-file compiler wrappers (`sccache`):** Disables `CARGO_INCREMENTAL=1`, misses linker/dependency/JS caches, and adds wrapper latency to every compile step.
