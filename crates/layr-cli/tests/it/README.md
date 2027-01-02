# Layr v2 Integration & Scenario Suite (`tests/it`)

Single integration test binary for `layr-cli`, organized by semantic hierarchy
(`pillar / area / scenario`). Directory structure is the source of truth.

## Rules

1. **Scenario vs crate test:** starts the `layr` binary or daemon -> `crates/layr-cli/tests/it/scenarios/`; pure library API or stateful model -> `crates/<crate>/tests/it/`.
2. **Depth cap = 3:** `pillar / area / scenario.rs`. A scenario becomes a folder (`scenario/{mod.rs, README.md, ...}`) only when it needs its own diagram or fixtures; it is still the leaf at level 3.
3. **Pillars are closed, areas are open:** pillars are `vcs`, `fs`, `caches`, `workflows`, `network`, `surface` (enforced by `meta/hygiene.rs`). Each area has a `README.md` with invariant, diagram, `<!-- tests:begin/end -->` table (auto-synced by `meta/readme_sync.rs`), and `Code:` paths.
4. **Tools (real vs shim):** format parsing -> L0 adapter corpus (`adapters/<tool>/formats/`); CLI & version transitions -> shell shims in `Sandbox`; real compilers/package managers -> L1 scenarios (`canary-v2.yml`).
5. **Backends & config:** all test settings live in [`.config/testkit.toml`](../../../../.config/testkit.toml) (`layr_testkit::TestConfig`), not ad-hoc env vars (`nextest --profile ci` / `--profile ci-<backend>` enables strict backend enforcement; `UPDATE_EXPECT=1` updates goldens/tables). Declare backend matrices via `layr_testkit::backends!` (`plain`, `btrfs`, `overlayfs`, `fuse`, `apfs`, `fskit`) and express differences only via `Caps`, never `match backend`. CI selects with `cargo nextest run --profile ci-btrfs -E 'test(/::btrfs$/)'`.
6. **Cost & network contracts:** unified compile-time-total `contract_rows!` tables under `tests/it/contracts/` (`vcs.rs`, `fs_pillar.rs`, `caches.rs`, `workflows.rs`, `network.rs`, `surface.rs`) with **zero exemptions**. Every process sharing a `LAYR_HOME` maps `<LAYR_HOME>/.cost-ledger` (`MAP_SHARED` `Ledger`, kernel `flock(LOCK_SH)`/`LOCK_EX` liveness, 4 role banks `Cli|Host|Node|Cc`, 22 in-process `Cost` meters + 2 external `CountingRelay` wire meters). A `const _: ()` block guarantees at compile time that every `Leaf` (bijected 1:1 with `Cli::command()` in `main.rs::surface_tests` + `layr-cc`) and every `NetOp` (plain 30-variant enum) has a contract row. Every row runs at both `World(N)` and `World(2N)` (linear total input), validates closed cost/net/wire vectors (`Exact` equality for counts, `Tight` `0 < m <= b <= m*9/8 + 64` for bytes, global CoW check for `Substrate`), enforces non-empty declarative `Witness` assertions, and cross-checks `PATH` shims, relay/endpoint counts, `PR_SET_CHILD_SUBREAPER` orphan detection, and Linux `lo`-only `LAYR_NETNS_CAGE=1` (`clippy.toml` `disallowed-methods` + `deny.toml` + `meta/hygiene.rs`). Run with `LAYR_DUMP_COST=1` when calibrating new rows.
7. **Adapter version gates:** `from` inclusive (`>=`), `until` exclusive (`<`), `except` exact `[major, minor, patch]`, sourced strictly from `crates/layr-cache/src/adapters/<tool>/adapter.toml`.

## Pillars

| Pillar | Scope | Directory |
|---|---|---|
| `vcs` | Lines, stacked layers, merge/conflicts, history, Git interop | [scenarios/vcs/README.md](scenarios/vcs/README.md) |
| `fs` | LayrFS VFS, daemon lifecycle, overlap radar, GC/sweep | [scenarios/fs/README.md](scenarios/fs/README.md) |
| `caches` | Build caches, adapters, action caches | [scenarios/caches/README.md](scenarios/caches/README.md) |
| `workflows` | Ephemeral `run`, diagnostics (`compare`/`minimize`/`bisect`), collaboration, release | [scenarios/workflows/README.md](scenarios/workflows/README.md) |
| `network` | Peer identity/trust, remotes, continuous sync, node accelerator | [scenarios/network/README.md](scenarios/network/README.md) |
| `surface` | CLI ergonomics, legacy aliases, MCP parity | [scenarios/surface/README.md](scenarios/surface/README.md) |
