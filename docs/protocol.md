# Layr Wire Protocol v2.2 Specification

This document is the normative specification for Layr's cross-device transfer protocol (`v2.2`), covering direct LAN/WAN peers (`peer://`), hosted `layr-cloud` (`layr://`), zero-knowledge object stores (`s3://`), and canonical Git remotes (`git://`).

Architectural rationale and rejected alternatives are recorded in [ADR-0008](adr/0008-peer-identity-and-symmetric-remote-mesh.md) and [ADR-0010](adr/0010-protocol-v2-2-evolution.md).

---

## 1. Transport & Versioning

### 1.1 Transport Layer

- `PeerServer` accepts HTTP/1.1 and HTTP/2 over TCP (`hyper_util::server::conn::auto::Builder`) with `TCP_NODELAY` enabled on both client and server sockets.
- `PeerClient` uses a pooled `reqwest::Client` (`pool_max_idle_per_host = 64`, `tcp_nodelay = true`). Over TLS (`https://` / `layr://`), ALPN negotiates HTTP/2 automatically. Over cleartext LAN/Tailscale (`peer://` / `http://`), HTTP/1.1 keep-alive connections are pooled across concurrent workers without requiring `h2c` prior knowledge.

### 1.2 Protocol Version Negotiation (`x-layr-proto`)

- Every HTTP response emitted by a v2.2 server (including errors and `304 Not Modified`) carries the response header:
  ```http
  x-layr-proto: 2.2
  ```
- A v2.2 `PeerClient` starts in an unknown version state and learns the server's version from the first response (typically `GET /v2/projects/{project}/meta` or `GET /v2/health`):
  - If `x-layr-proto` starts with `2.` and is not `2.0`, the client enables v2.2 features (`LID1`, `LBP1` Kind 3, request/response `zstd`, `LBP1` action bundles).
  - If `x-layr-proto` is absent or `2.0`, the client restricts requests to v2.0 formats (JSON `/has` and `/batch-get`, Kind-1/2 `LBP1`, uncompressed requests, raw action PUTs).
- **Backward Compatibility & Automatic Downgrade:**
  - Every v2.2 request degrades cleanly against a v2.0 server: if a v2.2-formatted request (`LID1`, `Content-Encoding: zstd`, Kind-3 `LBP1`, or `LBP1` action PUT) receives `400 Bad Request` or `415 Unsupported Media Type`, the client pins that `PeerClient` instance to v2.0 and immediately retries using the v2.0 encoding (for `batch-put`, falling back to single-object `PUT`s for the remainder of that push).
  - A v2.2 server accepts every valid v2.0 request unchanged (JSON `/objects/has` and `/objects/batch-get`, Kind-1/2 `/objects/batch-put`, raw `/action/{key}`, `/meta` without `have` or `Accept-Encoding: zstd`).

---

## 2. Authentication, Authorization & DoS Bounds

### 2.1 Request Signing (Ed25519)

All endpoints except `GET /v2/health`, `GET /metrics`, and `POST /v2/pair` require Ed25519 request signatures:

| Header | Description |
| --- | --- |
| `x-layr-peer` | Sender's cryptographic peer ID |
| `x-layr-ts` | Unix timestamp in seconds (trimmed; skew-checked within `MAX_CLOCK_SKEW_SECS = 300`) |
| `x-layr-sig` | Base64 Ed25519 signature over `layr:v2:req\nMETHOD\nPATH_AND_QUERY\nTS\nBLAKE3_HEX(WIRE_BODY)` (uppercase `METHOD`, trimmed `TS`) |
| `authorization` | Optional `Bearer <token>` (for `layr-cloud` gateways) |

**Wire-body signing rule:** The signature covers the exact bytes transmitted on the HTTP wire (i.e., compressed bytes when `Content-Encoding: zstd` is present), so authentication succeeds or fails **before** decompression or parsing.

### 2.2 Pre-Read Guards & Body Caps

Before buffering a request body, `PeerServer` enforces:

1. **Early peer lookup:** On every authenticated route, `x-layr-peer` must be present and resolve to a known peer in the host or project trust store (`401 Unauthorized` otherwise) *before* reading the body.
2. **Hard body limits (`http_body_util::Limited`):**
   - Public `GET /v2/health`, `GET /metrics`: `0 B` (rejects unauthenticated body buffering).
   - `POST /v2/pair`: `64 KiB` (`MAX_PAIR_BODY_BYTES`).
   - Authenticated `PUT /v2/objects/git/{oid}`: `1 GiB` (`MAX_SINGLE_GIT_BODY_BYTES`).
   - Authenticated `POST /v2/projects/{project}/push`: `256 MiB` (`MAX_PUSH_BODY_BYTES`); client `GET /meta` responses allow up to `1 GiB` (`MAX_META_BODY_BYTES`).
   - All other endpoints: `128 MiB` (`MAX_REQUEST_BODY_BYTES`).
   - Exceeding the limit returns `413 Payload Too Large` without allocating beyond the cap.
3. **Bounded zstd decompression:** Any request or response with `Content-Encoding: zstd` is decompressed incrementally via a streaming decoder enforcing the route's hard output ceiling without trusting frame content-size headers.

---

## 3. Binary Object & Wire Framing

### 3.1 Content-Addressed Blob Frames (`RAW1` / `CHK1`)

Layr blobs are content-addressed by 32-byte BLAKE3 `ObjectId`s and stored/transferred as self-describing frames:

```text
+---------------+------------------+----------------------+
| magic (4 B)   | raw_len (u64 LE) | zstd(payload)        |
+---------------+------------------+----------------------+
```

- `magic` is `b"RAW1"` (single payload) or `b"CHK1"` (JSON `ChunkManifest`).
- `ObjectId = BLAKE3(magic || 0x00 || payload)`.
- For network inputs (`validate_raw_blob_frame`, `put_blob_raw_frame`, read-through fetches, streaming cache materialization), `raw_len` MUST NOT exceed `MAX_BLOB_FRAME_RAW_LEN = 64 MiB` (checked **before** allocation). Both decompressed byte length (`== raw_len`) and BLAKE3 digest (`== ObjectId`) are verified, and `ChunkManifest.total_len` is bounded by `chunks.len() * MAX_BLOB_FRAME_RAW_LEN`. Local disk reads of pre-v2.2 private objects remain unrestricted for backward compatibility.
- Private layer objects (`LayerVisibility::Private` / `Asset`) are AEAD-encrypted (`LYRE2` XChaCha20-Poly1305; legacy `LYRE1` ChaCha20-Poly1305 remains readable) prior to framing and stored with mode `0600` (`?private=1` on single-object PUT; preserved across read-through materialization).

### 3.2 Variable-Size Chunk Manifests (`CHK1` + FastCDC)

```json
{
  "total_len": 2675761,
  "chunks": ["<64-hex-oid>", "..."],
  "chunk_lens": [241664, 319488, "..."]
}
```

- `chunk_lens` is optional (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`). When omitted, readers fall back to fixed `1 MiB` (`CHUNK_SIZE`) offsets for full backward compatibility with v2.0 manifests.
- `ObjectPool::ingest_cache` partitions build-cache files larger than `1 MiB` using deterministic Gear-hash **FastCDC** (`MIN = 64 KiB`, `AVG = 256 KiB`, `MAX = 1 MiB`, normalized chunking NC=2 with `MASK_S = !0u64 << 44`, `MASK_L = !0u64 << 48`, `GEAR[i] = u64_le(BLAKE3("LG" || i)[0..8])`) and populates `chunk_lens` so random-access `blob_window` and byte-exact checkout work directly over variable-length chunks.
- Regular VCS blobs (`put_blob` / `put_file`), `blob_object_id`, and fixed-block EROFS/ext4 chunked images keep their existing deterministic framing unchanged.

### 3.3 Binary ID Lists (`LID1`) & Bitmask Responses

Media type: `application/vnd.layr.ids-v2`

```text
LID1 (SHA-1 only):
+-------------+------------------+------------------+-------------------------+------------------------+
| "LID1" (4B) | blob_count (u32) | git_count (u32)  | blob_ids (32B * N)      | git_oids (20B * M)     |
+-------------+------------------+------------------+-------------------------+------------------------+

LID2 (variable-length Git OIDs, e.g. SHA-256):
+-------------+------------------+------------------+-------------------------+----------------------------------+
| "LID2" (4B) | blob_count (u32) | git_count (u32)  | blob_ids (32B * N)      | (oid_len (u8) | oid_bytes) * M   |
+-------------+------------------+------------------+-------------------------+----------------------------------+
```

- Integers are big-endian.
- Limits: `blob_count + git_count <= 65,536` on `/v2/objects/has`; `<= 4,096` on `/v2/objects/batch-get`.
- **Presence bitmask** (`POST /v2/objects/has` with `LID1` request): response is `application/octet-stream` of length `ceil((N + M) / 8)` bytes, LSB-first: bit `i` (`byte[i/8] & (1 << (i%8))`) is `1` iff the `i`-th ID in `[blob_ids..., git_oids...]` is present on the server (and pinned for GC).

### 3.4 Batch Object Container (`LBP1`)

Media type: `application/vnd.layr.batch-v2`

```text
Header:  "LBP1" (4B) | item_count (u32 BE)
Item[i]: kind (u8) | id_len (u8) | id_ascii (id_len B) | data_len (u32 BE) | data (data_len B)
```

| `kind` | Name | `id_ascii` | `data` | Notes |
| --- | --- | --- | --- | --- |
| `1` | `BATCH_KIND_BLOB` | 64-char hex `ObjectId` | Raw `RAW1`/`CHK1` frame (already zstd) | Never re-compressed at HTTP layer |
| `2` | `BATCH_KIND_GIT` | 40- or 64-char hex `GitOid` | Loose Git zlib frame (`zlib(hdr \|\| body)`) | Legacy v2.0 & single-object fallback |
| `3` | `BATCH_KIND_GIT_RAW` | 40- or 64-char hex `GitOid` | `kind_tag (1B) \|\| raw_git_body` | v2.2 cross-object zstd + pack-per-batch receive |

- `kind_tag` mapping for Kind 3: `1 = Commit`, `2 = Tree`, `3 = Blob`, `4 = Tag`.
- **Absent marker (v2.2 `LID1` `batch-get` only):** `data_len == 0` explicitly signals that the server does not hold `id_ascii`, preventing the client from retrying missing objects via individual `GET`s.
- `item_count <= 4,096`.

### 3.5 HTTP Compression Policy (`zstd`)

| Endpoint | Request `Content-Encoding: zstd` | Response `Content-Encoding: zstd` |
| --- | --- | --- |
| `GET /v2/projects/{p}/meta` | n/a | Yes (if client sends `Accept-Encoding: zstd`, raw `>= 256 B`, and compressed < raw) |
| `POST /v2/projects/{p}/push` | Yes (v2.2, `>= 256 B` and gainful) | No (uncompressed JSON response) |
| `POST /v2/projects/{p}/run` | Yes (v2.2, `>= 256 B` and gainful) | No (uncompressed JSON response) |
| `POST /v2/admin/{gc,prune}` | Yes (v2.2, `>= 256 B` and gainful) | No (uncompressed JSON response) |
| `POST /v2/objects/has` | Accepted on JSON and `LID1` (clients send uncompressed `LID1`) | JSON only (`>= 256 B`; bitmask is already compact) |
| `POST /v2/objects/batch-get` | Accepted on JSON and `LID1` (`LID1` is binary IDs) | **Only when response contains Kind-3 Git frames** (never double-compresses Kind-1/2) |
| `POST /v2/objects/batch-put` | **Only when request contains Kind-3 Git frames** (Kind-1 blobs partitioned into separate uncompressed batches) | No |
| `GET/PUT /v2/projects/{p}/action/{k}` | No (`LBP1` holds pre-compressed `RAW1`/`CHK1` frames) | No |

---

## 4. HTTP Endpoints

### 4.1 Discovery, Health, Metrics & Pairing

- `GET /v2/health` (public): Returns `HealthResponse { peer_id, name, pub_sign, pub_box, version: "2", push_expect_cas: true }` plus `x-layr-proto: 2.2`.
- `GET /metrics` (public): Prometheus exposition format (`layr_peer_*`, `layr_object_pool_*`, `layr_action_cache_*`).
- `POST /v2/pair` (public, body `<= 64 KiB`): Single-use pairing code exchange establishing mutual Ed25519 trust.

### 4.2 Project Metadata & Incremental Negotiation

#### `GET /v2/projects/{project}/meta`

Query parameters:
- `layers=<csv>` — requested layer names (or `*`), intersected with the authenticated peer's `layer:<name>` capabilities.
- `include_caches=0|1` — whether to include `cache_entries`.
- `have=<csv>` — up to **96** commit OIDs held locally by the client (omitting locked encrypted layers and lazy repos): Pass 1 emits distinct ref tips prioritized by `refs/heads/main`, other local refs, then `refs/remotes/*` (descending timestamp); Pass 2 walks first-parent chains with exponential skip-list sampling (`depth = 1, 2, 4, 8, ...`) strictly within known local commits.
- `since_ts=<i64>` — legacy v2.0 compatibility filter across commits, caches, changes, and attachments (applied only when `have` is absent; ETag reflects the filtered representation).

Behavior:
1. Server computes the **canonical ETag** `ETag: "m-<32-hex-blake3>"` over the full authorized snapshot with `common = []`, `cache_entries[*].last_used_at = 0`, and `cache_entries` sorted deterministically by `(commit_oid, cache_name, os, arch, toolchain, tree_id, created_at)` so read-only cache hits never churn the ETag.
2. If `If-None-Match` matches the canonical ETag, the server immediately returns **`304 Not Modified`** with an empty body (zero metadata serialization or object work on the client).
3. Otherwise, if `have` is non-empty and the server repo is not lazy, the server computes `common` — the subset of `have` OIDs reachable from the server's refs — and omits `common` and all of their ancestors from `snapshot.commits`, returning `snapshot.common = common` along with the canonical `ETag`.
4. Response is compressed with `zstd` when `Accept-Encoding: zstd` is advertised.

#### Client Sidecar Sync Cursor

Clients persist `<project_dir>/sync_cursors/<16-hex-blake3(remote\0url)>.json`:

```json
{ "etag": "\"m-...\"", "state_hash": "<32-hex>", "full_at": 1767091200, "fetch_only": false }
```

`state_hash` hashes `(remote_url, caches_mode, allowed_layers, sorted unlocked layer key_ids, sorted local refs, sorted local cache_entries)` and invalidates automatically if an eager cache entry's tree is absent from the local pool. Switching between `pull` and `pull --fetch-only` preserves `have` negotiation (avoiding redundant full-metadata downloads), while sending `If-None-Match` only when the saved cursor's `fetch_only` mode matches the current command so neither local `refs/heads/*` fast-forwards nor `refs/remotes/<remote>/*` tracking-ref updates are ever skipped by a `304`. Any local ref change (commit, undo, rebase), cache prune/GC, cache-mode switch (`on-demand` -> `--caches`), layer-filter change, or newly unlocked layer key automatically invalidates the cursor and triggers hydration of newly unlocked layer commits. Cursors are saved only after a complete pull (zero missing objects), lazy repos never store/use a cursor, and cursors force a full reconciliation at least every 24 hours (`CURSOR_FULL_SYNC_SECS = 86400`).

#### `POST /v2/projects/{project}/push`

- Accepts `ProjectPushRequest` (optionally `Content-Encoding: zstd`, optional `delta: true` flag when trimmed against `common`).
- **Delta push parent check:** When `delta == true`, before applying metadata the server verifies that every commit parent referenced by `req.commits` and every non-tag `req.refs` target not included in `req.commits` itself is reachable from the server's refs and present in the server's object pool. If a concurrent ref deletion + GC removed that parent, the server returns **`409 Conflict`**; the client automatically retries once with a full push (`common = []`, `delta = false`). Full pushes and v2.0 clients (`delta = false`) are never blocked by shallow/external parents.
- **Atomic `--expect` CAS:** When `expected_main_oid` is set, `refs/heads/main` is checked inside the SQLite write transaction (`409 Conflict` on mismatch).
- Enforces layer visibility immutability, signed key-rotation proofs, zero-leak `LYRE2`/`LYRE1` checks, fast-forward/refusal rules, and protected-ref check/approval gates.

### 4.3 Object Transfer

- `POST /v2/objects/has` (`read`): Accepts JSON `ObjectsHasRequest` or `LID1` (`<= 65,536` IDs). Checks presence in parallel (`rayon` for blobs, pack-index + loose check for Git), touches mtimes, and pins present objects against concurrent GC. Returns JSON `ObjectsHasResponse` or LSB-first bitmask.
- `POST /v2/objects/batch-get` (`read`): Accepts JSON or `LID1` (`<= 4,096` IDs).
  - Streams up to `48 MiB` of Kind-1 blob frames and `16 MiB` of Kind-3 raw Git objects (`48 MiB` Kind-2 for JSON clients) per response; remaining IDs are omitted so the client requests them in a smaller follow-up wave.
  - Under `LID1`, missing objects are emitted as zero-length absent markers; responses containing Kind-3 frames are compressed with `zstd` when requested.
- `POST /v2/objects/batch-put` (`write`): Accepts `LBP1` (Kinds 1, 2, and 3) with optional `Content-Encoding: zstd`. Validates `raw_len <= 64 MiB` and BLAKE3/SHA-1 hashes before storing, writes Kind-3 batches of `>= 100` objects directly into a single Git `.pack`/`.idx` (`sync_all` before rename), and pins stored objects for GC.
- `GET /v2/objects/blob/{oid}` (`read`) / `PUT /v2/objects/blob/{oid}[?private=1]` (`write`): Single raw `RAW1`/`CHK1` frame transfer (used for objects `> 16 MiB`, private blobs, or v2.0 fallback).
- `GET /v2/objects/git/{oid}` (`read`) / `PUT /v2/objects/git/{oid}` (`write`): Single loose zlib Git object transfer.

### 4.4 Action Cache (`layr-cc` & Remote Memo)

- `GET /v2/projects/{project}/action/{key}` (`read`):
  - Returns `x-layr-object-id: <64-hex-oid>`.
  - If client sends `Accept: application/vnd.layr.batch-v2`, the server streams the pre-compressed `RAW1`/`CHK1` frame closure directly from the object pool inside an `LBP1` bundle (zero server decompression/recompression). Otherwise returns raw payload bytes for v2.0 compatibility.
  - Server throttles SQLite `last_used_at` updates to at most once per hour (`ACTION_LAST_USED_MIN_UPDATE_SECS = 3600`), eliminating SQLite write-lock contention on concurrent compiler cache hits.
- `PUT /v2/projects/{project}/action/{key}` (`write`):
  - Requires `x-layr-object-id: <64-hex-oid>`.
  - If `Content-Type: application/vnd.layr.batch-v2`, the server parses and verifies the `LBP1` blob bundle (validating root `ObjectId` and every chunk frame) and stores frames directly without re-compressing. On `400`/`415` from a v2.0 server, clients downgrade and retry with raw `application/octet-stream`.

### 4.5 Remote Execution & Administration

- `POST /v2/projects/{project}/run` (`run`): Executes ephemeral `layr run --on <peer>` and returns `RemoteRunResponse`.
- `GET/POST /v2/admin/{status,gc,prune}` (`read`/`write`): Peer store policy inspection and GC control.

---

## 5. Transfer Algorithms & Non-Peer Transports

### 5.1 Push Optimization

1. Prunes unreachable abandoned/amended/undone local commits from the outgoing snapshot (`prune_unreachable_push_commits`: encrypted layers stay rooted at same-layer refs; non-encrypted layers root at same-layer refs, peeled annotated tags, changes, and pushed cache entries), then negotiates `common` and server version in one compressed `GET /v2/projects/{project}/meta?have=...&include_caches=0` (using two-pass `build_have_oids`: distinct ref tips first, then exponential ancestors) and augments `common` with `existing.refs` targets on non-lazy peers.
2. Walks only commits outside `ancestry(common)`, diffing each Git commit tree (and peeled annotated-tag target commit) against its parent tree(s) so unchanged subtrees and files are never read or queried (`O(changed paths)`).
3. **Small-push `/has` bypass:** When `common` is non-empty, `include_caches == false`, total candidate objects `<= 64`, and total loose size `<= 1 MiB`, the client skips `/v2/objects/has` and pushes directly, saving an entire RTT.
4. Batches uploads in `LBP1` (`<= 256` items, `<= 32 MiB`, single items `> 16 MiB` sent via single PUT) using Kind 3 + `zstd` for Git objects on v2.2 peers.

### 5.2 Pull Optimization & Path-Sorted Kind-3 Git Batches

1. Sends `If-None-Match` (when cursor valid) and `have` OIDs to `GET /meta`. On `304`, pull finishes in **1 RTT, 0 payload bytes, 0 object reads**.
2. Pulls missing Git commits/tags/trees in breadth-first waves, pruning unchanged subtrees against locally known parent trees when cursor-hydrated.
3. Collects all newly needed Git blobs with their `(basename, full_path, history_order)` sort key so related file versions land adjacent inside each `batch-get` (up to `1,024` IDs / `16 MiB` raw), maximizing cross-file zstd compression (comparable to Git pack deltas without server-side delta search CPU).
4. Stores Kind-3 batches of `>= 100` objects directly into one atomic `.pack`/`.idx` file (`put_git_objects_batch`), eliminating loose-file inode/fsync churn on cold clones.

### 5.3 Cache Materialization & Read-Through Cascade

- `ObjectPool::checkout_cache_tree` and streaming CI `stream_fetch_and_warm_cache` share one unified bounded-RAM BFS-wave implementation (`layr_objects::materialize_cache_tree`): tree levels, file roots (waves of `2,048`), and `CHK1` chunks (waves of `<= 256` chunks) are fetched in batches, verified, and written in parallel with permissions and deepest-first mtimes.
- `ReadThroughCascade` deduplicates concurrent requests for the same `ObjectId` via an in-flight single-flight table (`InflightSlot`) and serves both `fetch_blob` and `fetch_blobs_batch` through pipelined `LID1`/`LBP1 batch-get`.

### 5.4 Zero-Knowledge S3 Conditional Metadata Merge (`s3://`)

S3 object uploads are content-addressed and idempotent. To prevent lost updates when concurrent peers push metadata (`projects/{project}/meta.json`), `sync_push` requires an `ETag` validator for existing metadata (failing closed if absent) and writes ancestry-aware merged metadata (never rewinding a concurrently advanced remote branch) conditionally using `If-Match: <etag>` (or `If-None-Match: *` when creating), retrying up to 4 times on `412 Precondition Failed` or `409 Conflict` across native SigV4, custom HTTP S3, AWS CLI (`s3api put-object`), and locked `s3+file://` local directories; unconditional uploads always fail closed on `409`/`412`.

### 5.5 Incremental Canonical Git Fetches (`git://`)

When fetching from a `git://` remote into a non-lazy local repo, `git_fetch_public_with_have` acquires `ObjectPool::import_pin()`, populates a temporary Git repo with `objects/info/alternates` pointing to the pool's Git object directory and `packed-refs` advertising local commits as `refs/layr-have/*`, runs `git fetch`, and imports only objects returned by `git rev-list --objects <tip> --not --glob=refs/layr-have/*`. This eliminates full-history re-transfers on incremental pulls.

### 5.6 Block-Device & EROFS Cache Acceleration (`layr-node`)

- **Chunk-aligned EROFS packing:** `erofs.rs` sorts data files into `(tier, size >= chunk_size, idx)` and aligns the metadata region end, tier boundaries, and every file `>= chunk_size` to `chunk_size` boundaries (`256 KiB`), preventing small-file size drift from shifting downstream big-file chunk hashes across rebuilds.
- **Concurrent `ublk` reads:** `ublk.rs` dispatches `UBLK_IO_OP_READ` requests via `BlockBackend::dispatch_read` (async on Tokio for chunked/CoW devices, keeping remote misses off blocking OS threads) while keeping all `io_uring` SQE/CQE ownership strictly on the queue thread via a nonblocking `eventfd` (`IORING_OP_POLL_ADD`), draining in-flight reads before any write/flush and returning `-ENOTSUP` for unsupported `WRITE_ZEROES`.

---

## 6. Deterministic Cost Model

All protocol operations increment deterministic counters in `layr_objects::cost::Cost` (exported via `--cost-out <path>` and enforced by automated cost-contract tests):

| Counter | Measures |
| --- | --- |
| `NetRequests` | Network requests across all `MeteredHttpClient` transports (Peer, S3, OCI, Release — including redirect hops) and audited network subprocesses (`git`, `aws`) |
| `NetBytesSent` | Request path+query and wire body bytes sent |
| `NetBytesReceived` | Wire response body bytes received (pre-decompression, including drained acks) |
| `NetObjectsSent` | Objects uploaded via batch or single-object transfers |
| `NetObjectsReceived` | Objects received via batch or single-object fetches |
| `ObjectBytesHashed` | Bytes hashed via BLAKE3 / Git SHA-1 |
| `ObjectBytesTranscoded` | Bytes compressed or decompressed via zstd / Git pack encoding |
| `ObjectReads` / `ObjectsWritten` | Local pool object reads and writes |

### Expected Complexity Targets

| Operation | Wire Bytes | HTTP Requests | Local Object Reads |
| --- | --- | --- | --- |
| Idle peer pull (`304`) | `O(1)` (`0` body) | `1` | `0` |
| Incremental `k`-commit pull | `O(changed paths)` (zstd) | `O(1 + D + ceil(objs/1024))` (`D` = tree depth) | `O(changed trees)` |
| Small 1-line peer push (`<= 64` objs) | `O(changed paths)` (zstd) | `2–3` | `O(changed trees)` |
| On-demand cache fork (cold) | `O(unique cache chunks)` | `O(D + ceil(roots/2048) + ceil(chunks/256))` | `O(unique cache objs)` |
| Action cache hit (`layr-cc`) | `O(compressed artifact)` | `1` | `1` (server raw frame) |
| Incremental `git://` pull | `O(Git pack delta)` | `1` Git negotiation | `O(new objects)` |
