# ADR-0010: Protocol v2.2 Evolution — Incremental Sync, Binary Framing, and Content-Defined Cache Deduplication

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

Real-world multi-host benchmarks on a 69-crate Rust + TypeScript monorepo (`arb2`, ~3,176 commits, 1.54 GB Cargo build cache) across LAN and emulated WAN (`40 ms` RTT / `50 Mbps`) exposed seven systemic inefficiencies in Layr protocol v2.0:

1. **Full metadata & object rescans on idle and incremental syncs:** Every `layr pull` and `layr push` fetched the full uncompressed `ProjectMetaSnapshot` (~3 MB), scanned tens of thousands of local Git objects (`50k–88k` reads), and sent megabytes of JSON `/objects/has` lists (`11.1 MB` wire for an `8.6 KB` 1-line push).
2. **Per-object HTTP/1.1 chattiness on cache forks:** Materializing an on-demand build cache triggered thousands of sequential single-object `GET`s (`1,278` objects in `85.88 s` over `40 ms` WAN) and allowed concurrent foreground/prefetch requests to duplicate up to `+37.5%` of wire bytes.
3. **No cross-object compression on Git history transfers:** Sending individually zlib-compressed loose Git objects prevented cross-file compression across similar commits and caused heavy per-file inode/fsync overhead on cold clones.
4. **Full-history `git://` pulls:** Incremental fetches from canonical Git remotes ran inside a bare temp repo without `alternates` or `have` refs, re-downloading the entire repository pack (`352 MB`) for a 1-commit pull.
5. **Fixed-boundary cache chunking & EROFS chunk shift:** Fixed `1 MiB` chunking yielded only ~7% chunk reuse across rebuilt Rust artifacts (`>1 MiB`), and unaligned EROFS packing allowed a single small-file change to shift every subsequent `256 KiB` block hash.
6. **Redundant compression and SQLite write contention in `layr-cc`:** Action cache hits decompressed/recompressed blobs on both client and server and issued a SQLite write transaction on every read hit.
7. **Protocol edge-case hazards:** Unchecked `raw_len` before allocation, unbounded HTTP body buffering before peer authentication, S3 metadata lost-update races, missing `CowBlockDevice` read-modify-write locking, and serialized single-threaded `ublk` reads.

## Decision

Evolve the existing HTTP protocol in place as **Layr v2.2** — zero new HTTP endpoints, full bidirectional compatibility with v2.0 peers — documented normatively in [docs/protocol.md](../protocol.md).

### 1. Capability Negotiation & Fail-Safe Downgrade

- Every v2.2 server reply emits `x-layr-proto: 2.2`.
- `PeerClient` adopts v2.2 encodings only after observing `x-layr-proto: 2.x` (`x != 0`) and automatically downgrades to v2.0 with a single retry on `400` or `415`.

### 2. Incremental Metadata & History Negotiation (`have` / `common` + Sidecar Cursor)

- `GET /v2/projects/{project}/meta` accepts up to 96 exponentially sampled `have=<oid,...>` commit OIDs, computes a canonical `ETag` (invariant to `cache_entries.last_used_at` and `common`), returns `304 Not Modified` on match, and otherwise trims `common` + ancestors from `commits` while returning `common`.
- Clients persist a local sidecar `SyncCursor` keyed by `(remote, url)` and hashed over `(url, caches_mode, allowed_layers, unlocked layer key IDs, sorted local refs, sorted local cache_entries)`. Any local mutation or scope change invalidates the cursor automatically; lazy repos never use cursors.
- `POST /v2/projects/{project}/push` verifies external parents of delta commits are reachable on the server (`409 Conflict` triggers an automatic one-shot full-push retry).

### 3. Binary ID Lists (`LID1`), Bitmasks, `LBP1` Kind-3 & Bounded HTTP `zstd`

- `/v2/objects/has` and `/v2/objects/batch-get` accept compact binary `LID1` requests (`application/vnd.layr.ids-v2`), returning LSB-first presence bitmasks on `/has` and explicit zero-length absent markers on `/batch-get`.
- `LBP1` adds **Kind 3 (`BATCH_KIND_GIT_RAW`)**: uncompressed `kind_tag || body` sorted by `(basename, path, history)` and wrapped in HTTP `Content-Encoding: zstd`, achieving cross-object compression without server-side delta search. Kind-3 batches of `>= 100` objects write directly into one atomic `.pack`/`.idx` on receipt.
- Pre-compressed Kind-1 (`RAW1`/`CHK1`) and Kind-2 (zlib Git) frames are never double-compressed at the HTTP layer.
- Small delta pushes (`<= 64` objects, `<= 1 MiB`, non-empty `common`, no caches) bypass `/objects/has` entirely.

### 4. Unified Bounded-RAM Cache Materialization & Single-Flight Read-Through

- `ObjectPool::checkout_cache_tree` and streaming CI `stream_fetch_and_warm_cache` share `layr_objects::materialize_cache_tree`, fetching tree levels, file roots, and `CHK1` chunks in bounded BFS waves (`2,048` roots / `256` chunks).
- `ReadThroughCascade` deduplicates concurrent requests per `ObjectId` via `InflightSlot` and batches misses over `LID1`/`LBP1 batch-get`.
- `GET/PUT /v2/projects/{project}/action/{key}` negotiates `LBP1` raw-frame bundles to avoid double compression, and servers throttle `last_used_at` SQLite updates to 1 hour.

### 5. Content-Defined Cache Chunking (FastCDC), Aligned EROFS, Concurrent `ublk`, Incremental `git://`, and S3 CAS

- `ObjectPool::ingest_cache` chunks build-cache files `> 1 MiB` using deterministic Gear-hash FastCDC (`64 KiB / 256 KiB / 1 MiB`) recorded in `ChunkManifest.chunk_lens` (optional for backward compatibility), increasing chunk reuse on rebuilt artifacts from ~7% to ~44%.
- `erofs.rs` sorts and aligns metadata end, tier boundaries, and files `>= chunk_size` to `chunk_size` boundaries to stop small-file drift from shifting large-file chunks.
- `ublk.rs` dispatches reads via `BlockBackend::dispatch_read` (async on Tokio for chunked/CoW backends) coordinated with the `io_uring` thread via nonblocking `eventfd` (`IORING_OP_POLL_ADD`), draining reads before writes/flushes.
- `git_fetch_public_with_have` attaches `objects/info/alternates` and `refs/layr-have/*` under `ObjectPool::import_pin()` so `git://` pulls transfer only new pack deltas.
- S3 metadata updates use `If-Match` / `If-None-Match: *` with up to 4 merge retries to prevent concurrent lost updates.

## Invariants

1. **Zero-leak and signature integrity:** Ed25519 signatures authenticate the exact wire bytes before decompression; unknown peers and per-route oversized bodies (`0 B` public GETs, `64 KiB` `/pair`, `128 MiB` batch endpoints, `256 MiB` `/push`, `1 GiB` single Git `PUT`) are rejected pre-read; `raw_len <= 64 MiB` on network frames and BLAKE3/SHA-1 hashes are verified before any disk write; private blobs always preserve mode `0600`.
2. **Strict backward compatibility:** v2.2 clients interoperate transparently with v2.0 servers and vice versa without manual configuration.
3. **Zero double compression:** Already-compressed `RAW1`/`CHK1` frames are never wrapped in HTTP `zstd`.
4. **Deterministic cost observability:** Every network request, wire byte, object transfer, hash, and transcode updates `layr_objects::cost::Cost` and is guarded by deterministic cost-contract tests.

## Consequences

- Idle peer pulls drop to 1 RTT, 0 response body bytes, and 0 local object reads.
- Incremental pushes and pulls scale with changed paths rather than repository history size.
- WAN on-demand cache forks shift from thousands of sequential RTTs to a handful of pipelined batches with zero duplicate downloads.
- Cold clones transfer cross-file zstd-compressed Git batches directly into packs, and incremental `git://` pulls match native `git fetch`.
- `layr-net` stays modular (`wire.rs`, `negotiate.rs`, `transfer.rs`, `fetch_warm.rs`) with lower total complexity in `remote.rs` and `protocol.rs`.

## Rejected Alternatives

- **Protocol v3 with a brand-new endpoint surface or custom binary RPC:** Unnecessary; HTTP framing with `x-layr-proto: 2.2`, `LID1`, `LBP1` Kind 3, and `zstd` achieves the same wire and RTT efficiency while remaining proxy-friendly, inspectable, and seamlessly backward compatible.
- **Server-assigned monotonic `since_seq` cursors:** Fragile across peer mesh topologies, S3 restores, and database re-inits; commit-graph `have`/`common` plus content-derived canonical `ETag`s are stateless, self-healing, and work uniformly across any peer.
- **Rsync rolling-checksum deltas over stored chunks:** Incompatible with content-addressed pre-compressed zstd blobs without decompressing on the server; FastCDC at ingest time achieves block-level deduplication natively in the content-addressed store with zero server CPU.
- **Forcing cleartext HTTP/2 (`h2c` prior knowledge):** Breaks standard HTTP/1.1 reverse proxies and older servers; `hyper` auto-detects HTTP/1.1 + HTTP/2 while pooled keep-alive + batching eliminates RTT bottlenecks over both LAN and WAN.
- **Streaming custom Git thin packs on `/batch-get`:** Requires expensive server-side delta search; path-sorted `LBP1` Kind-3 batches with streaming `zstd` reach comparable compression ratios at a fraction of the CPU and code complexity.
