# Deprecated cache features

This release deprecates three v2 features that had little use and duplicated other paths. All CLI commands, JSON fields, and GitHub Action inputs remain backward compatible via thin shims.

## `layr-rustc`

`layr-rustc` / `layr2-rustc` now runs as a transparent passthrough to `rustc` (no compiler caching); `layr-cc` for C/C++ is unchanged. Workflows using `enable-rustc: "true"` in the Layr GitHub Action continue to work with a deprecation warning. Prefer build-cache sharing via `layr cache` and `layr run`.

## `layr cache retest`

The hidden `layr cache retest` subcommand is deprecated and runs the command uncached with a warning pointing to `layr run --memo <name> -- <command>`.

## Cargo sweep

Layr no longer prunes Cargo `target` folders before a save.

- `layr cache save --sweep`, `layr snap --artifact … --sweep`, and the Action's `sweep` input remain accepted as deprecated no-ops (printing a warning on stderr when not under `--json`).
- `layr cache sweep [name]` and `layr sys sweep [name]` accept the optional `[name]` argument as a deprecated no-op and sweep orphan run state project-wide.

## EROFS build images and by-name mounts

- `layr snap --artifact … --format erofs` / `layr cache save --erofs` builds EROFS images for clean, zero-obligation builds and skips only partial builds carrying pending obligations (`reason: "image"`).
- By-name `layr node mount` / `layr fork --pod-id` mounts attach raw non-evidence images (including newest-entry fallback for raw images); build images attach by `--tree-id`.

## JSON output

- `layr cache stats --json`, `layr sys stats --json`, and MCP `layr_sys_stats` preserve `rustc_cache` (zeroed counters) and `caches.retest_cache_count: 0`.
- `layr cache sweep --json` preserves `caches: []` alongside `run_state`.
- `layr cache save --json` keeps `saved[]` restricted to published entries (non-null `bytes`/`tree`) and reports skipped caches in an additive top-level `skipped[]` array.
