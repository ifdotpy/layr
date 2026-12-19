# Deprecated cache features and compatibility changes

This release deprecates three v2 features (`layr-rustc`, `layr cache retest`, and Cargo sweep) while keeping CLI commands, JSON fields, and GitHub Action inputs backward compatible via thin shims. One intentional behavior change remains for by-name `node-erofs` build-image mounts (described below).

## `layr-rustc`

`layr-rustc` / `layr2-rustc` now runs as a transparent passthrough to `rustc` (no compiler caching); `layr-cc` for C/C++ is unchanged. Workflows using `enable-rustc: "true"` in the Layr GitHub Action continue to work with a deprecation warning. Prefer build-cache sharing via `layr cache` and `layr run`.

## `layr cache retest`

The hidden `layr cache retest` subcommand is deprecated and runs the command uncached in the selected line root with a warning pointing to `layr run --memo <name> -- <command>`, preserving the JSON `hash` field for existing consumers.

## Cargo sweep

Layr no longer prunes Cargo `target` folders before a save.

- `layr cache save --sweep`, `layr snap --artifact … --sweep`, and the Action's `sweep` input remain accepted as deprecated no-ops (printing a warning on stderr when not under `--json`).
- `layr cache sweep [name]` and `layr sys sweep [name]` accept the optional `[name]` argument as a deprecated no-op and sweep orphan run state project-wide.

## EROFS build images and by-name mounts (intentional behavior change)

- `layr snap --artifact … --format erofs` / `layr cache save --erofs` builds order-flattened EROFS images for plain outputs and clean zero-obligation builds (use `--erofs` only for complete builds; partial builds carrying pending obligations are skipped with `reason: "image"`).
- By-name `layr node mount` / `layr fork --pod-id` mounts attach raw non-evidence (`noop`) images only (and require a NodeDaemon reporting `raw_images_by_name`); build images attach explicitly by `--tree-id`.
- In `integrations/github-action`, `mode: save` publishes trees (`--format tree`), so `mode: mount` for build caches falls back gracefully from `node-erofs` to verified streaming `fetch-warm` (`backend=peer` or `backend=s3`).

## Legacy 2.15.x cache rows

- Clean builds publish under unprefixed `<toolchain>` keys (directly shared with 2.15.x peers); partial builds with pending obligations publish under `v3/<toolchain>`.
- Legacy 2.15.x rows warm automatically on upgrade (Node installs are verified against the workspace lockfile and staged `node_modules`). Set `LAYR_CACHE_LEGACY_ROWS=0` to require v3 sidecar evidence strictly.

## JSON output

- `layr cache stats --json`, `layr sys stats --json`, and MCP `layr_sys_stats` preserve `rustc_cache` (all 7 zeroed counters including `remote_hits` and `remote_errors`) and `caches.retest_cache_count: 0`.
- `layr cache sweep --json` preserves `caches: []` alongside `run_state`.
- `layr cache save --json` keeps `saved[]` restricted to published entries (non-null `bytes`/`tree`) and reports skipped caches in an additive top-level `skipped[]` array.
