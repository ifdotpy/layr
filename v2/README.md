# Layr v2 Workspace

Side-by-side implementation of the Layr v2 architecture (`docs/adr/0001`–`0008`).

## Crates

| Crate | Role |
|---|---|
| `layr-objects` | BLAKE3/SHA-1 content-addressed object pool, ChaCha20-Poly1305 AEAD + X25519 private layer keys, native Git loose codec, reflink helpers, cross-project GC |
| `layr-core` | Per-project SQLite WAL metadata, independent stacked layer DAGs (`main` = Git SHA-1, `private` = encrypted), commit-message leak guard, 3-way merge with first-class conflicts, revsets, atomic `op_log`/`undo`, local lines, O(dirty) overlap radar, native `.git/` interop |
| `layr-vfs-core` | Shared cross-OS LayrFS engine: `Arc`-shared `TreeCache`, generational `InodeSlab` (`nlookup` refcounting), 1-ms stacked `EpochManager`, CRC32 `MetadataJournal`, stable `ReaddirCache` cursors, bounded `FdCache`, deterministic `MtimePolicy`, `OverlapRegistry`, `FsMonitorLog`, `ProjectVfs` |
| `layr-vfs-fskit` | macOS 27 FSKit C ABI staticlib (`liblayr_vfs_fskit.a`) + bridging header (`include/layr_vfs_fskit.h`) + thin Swift shim (`swift/LayrFS2Shim.swift`) |
| `layr-vfs-fuse` | Linux FUSE3 adapter (`--no-open`, `io_uring` with `/dev/fuse` fallback, `FuseHub`, `ENOSYS` `opendir`, stable `readdir`/`readdirplus`) |
| `layr-cache` | First-class build caches (`inherit-warm`, native reflink + managed symlink, `CargoAdapter`/`NodeAdapter`/`NinjaAdapter`), `layr-cc` C/C++ action cache, `retest` memoization |
| `layr-net` | Ed25519/X25519 `Peer` identity, 1-command LAN pairing, HTTP/1.1+HTTP/2 `PeerServer`/`PeerClient` (incl. remote `run`), unified `Remote` mesh (`peer://`, `layr://`, `s3://`, `git://`), `ReadThroughCascade` |
| `layr-collab` | Lightweight `Change`, unified signed immutable Ed25519 `Attachment` (`check`/`review`/`artifact`/`screenshot`), merge gate, Atomic Merge-with-Warm-Cache |
| `layr-run` | Unified ephemeral `Workspace::run` (local, `--check`, `--on <peer>`), automated `bisect`, and `drain_merge_queue` |
| `layr-cli` | Single binary `layr2` + `layr-cc` multicall + thin `layr2 host` + `layr2 import-v1` non-destructive migrator |

## Working across lines

- `status` checks the edited paths in sibling workspaces. It labels unsaved edits
  `also dirty in` and committed changes still pending against main `unlanded in`.
  JSON includes the latter in both `overlaps` and `unlanded_overlaps`, and lists
  workspaces without live coverage in `uncovered_lines`. The `last_dirty` count in
  `line list` is the last observation and can be stale.
- `fork --from-line` isolates managed build directories, including unsaved outputs.
  With `--mount all`, inspect `caches` in JSON for exact or ancestor hits, preserved
  builds, cold starts and missing declarations. A copied build must pass the
  relocation adapter before use. On filesystems without reflinks, isolation
  requires copying the build files, even when no caches are selected for restore.
- A failed local `run --freeze-on-fail --json` returns the executed workspace's
  `state_id`. Inspect it with `debug restore <state_id> --out <directory>`.
  The snapshot includes recent outputs in managed caches, selected by file
  modification time at command start. GC keeps snapshots while their local
  manifests exist. Checks can keep their own logs longer.

## Building & Testing

```bash
# All crates (macOS arm64 & Linux x86_64)
cargo test --workspace

# macOS FSKit staticlib + Swift 6 shim verification (isolated DerivedData, never touches /Users/igor/Applications/Layr.app)
./crates/layr-vfs-fskit/swift/build-fskit.sh
```

## Local run inputs

`layr run` checks the selected commit. `layr run --work --check test` freezes
tracked and new non-ignored files before queueing. It leaves the source Git
index and HEAD untouched. Save changes to `layr.toml` and upper layers first.
Work attempts neither certify a commit nor publish its caches. The JSON
`run` field identifies the attempt, input tree, layer snapshot and whether
the source still matches at completion. A checkpoint does not advance HEAD.
A named check uses the selected revision's configuration with the project
overrides. A missing definition fails explicitly.

To recover a retained local work input, use `layr fork trial --from run:<id>`
with the full `run.id`. Two forks of that ID start with the same public files,
base revision and accessible committed layers. Each gets its own writable
workspace. The input expires with the report. Access is checked again.
Use `--from-line` to copy live edits, including private ones.

For result reuse, name both `inputs` and `tools` in the check declaration.
List each required tool separately, for example `tools = ["node", "pnpm"]`.
Use `tools = []` only for checks with no versioned tool dependencies.
Local checks with `tools` omit `LAYR_RUN_ID` and `LAYR_COMMIT`. Changes to
the inherited environment prevent reuse, including per-call IDs set by a
client. A persistent MCP process keeps that environment stable. Layr reserves
`LAYR_LEASE_TICKET` for nested commands. Ordinary commands retain both IDs.
Older checks without this declaration run again. A missing or unknown tool
also forces execution. Compatible build caches remain available in either case.

## Background runs

Use `layr run --bg --work --check test` to get an ID after input capture.
A detached local worker shares the regular FIFO lease. Read a page with
`layr run --id ID --cursor 0` and pass the returned byte cursor back for
the next page. Pages carry UTF-8 `log` or raw `bytes` for binary fragments.
Use `--wait` to return the command's exit code, or `--cancel` to stop the
queued attempt or its running process group. The MCP `layr_run` fields
have the same names without dashes. A lost worker reports `lost` until GC
removes its unlocked spool. The last 32 completed local attempts share the log retention window,
including foreground, MCP and preview checks.

## Comparing experiments and previewing a merge

A local check can name public files relative to the workspace. Each attempt
collects them before cleanup, including on failure. Such checks always execute.
Only regular files without symlinks or hard links are eligible. Managed cache
directories and paths present before execution are ineligible. Missing or
ineligible outputs are listed under
`output_errors` without changing the exit status.

```toml
[checks.bench]
command = "./benchmark"
tools = []
artifacts = ["out/report.txt"]
metrics = "out/metrics.json"
```

The metrics file is a JSON object up to 64 KiB, for example
`{"p95":{"value":7.5,"unit":"ms"}}`. Use `layr run --id NEW --compare OLD`
for new minus old. Deltas require matching check fingerprints, lease modes and slot counts,
input kinds, exit codes and units. An unknown environment, missing measurement
or unit change yields a status. Read files with
`layr run --id NEW --artifact out/report.txt --cursor 0`. The MCP parameters
are `compare` and `artifact`. When conditions differ, `comparison.differences`
lists the mismatched fields. A fingerprint covers the check, environment,
declared tools and layer context. The report omits environment values.

Use `layr land --preview --json` on a clean source to build a candidate
against the current target. Local checks come from the target configuration.
The preview publishes no check proofs or caches. An unprotected candidate
returns `unchecked`. The returned `apply` arguments pin the source commit
and guard the target with `--expect`. Use `preview: true` in `layr_land` for
the same report.

Direct `land` skips fully confirmed checks. If any required check is missing,
it runs the whole set in order. Only a successful merge publishes the staged
local caches together with the target update. Remote checks run without
saving caches during this step.
