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

## Building & Testing

```bash
# All crates (macOS arm64 & Linux x86_64)
cargo test --workspace

# macOS FSKit staticlib + Swift 6 shim verification (isolated DerivedData, never touches /Users/igor/Applications/Layr.app)
./crates/layr-vfs-fskit/swift/build-fskit.sh
```
