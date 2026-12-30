# Removed cache features and compatibility changes

`layr-rustc`, `layr cache retest`, and Cargo sweep were deprecated first and kept as thin shims. Those shims are now removed, together with their JSON fields and GitHub Action inputs. Other intentional behavior changes (by-name `node-erofs` mounts, CLI/daemon skew, and Linux `< 6.6` live FUSE lines) are listed below.

## `layr-rustc`

The `layr-rustc` / `layr2-rustc` passthrough is removed, and so is the `enable-rustc` input of the Layr GitHub Action. A `layr` binary started under one of these names no longer runs `rustc`.

- **Migration:** unset `RUSTC_WRAPPER=layr-rustc`, delete any `layr-rustc` symlink, and drop `enable-rustc` from workflows. A workflow that pins an older Action revision with `enable-rustc: "true"` and installs the latest Layr fails until you do. The passthrough cached nothing, so builds do not get slower.
- Share build caches with `layr cache` and `layr run`. `layr-cc` for C/C++ is unchanged.

## `layr cache retest`

The hidden `layr cache retest` subcommand is removed. Use `layr run --memo <name> -- <command>`.

## Cargo sweep

Layr no longer prunes Cargo `target` folders before a save.

- `layr cache save --sweep` and the Action's `sweep` input are removed. Delete the flag: `layr cache save` now rejects it.
- `layr cache sweep [name]` and `layr sys sweep [name]` accept the optional `[name]` argument as a deprecated no-op and sweep orphan run state project-wide.

## EROFS build images and by-name mounts (intentional behavior change)

- `layr snap --artifact … --format erofs` / `layr cache save --erofs` builds order-flattened EROFS images for plain outputs and clean zero-obligation builds (use `--erofs` only for complete builds; partial builds carrying pending obligations are skipped with `reason: "image"`).
- By-name `layr node mount` / `layr fork --pod-id` mounts (including with `--from-state`) attach raw non-evidence (`noop`) images only and require a `layr-node` daemon advertising `raw_images_by_name` on `/v1/health`; build images attach explicitly by `--tree-id`.
- **CLI / `layr-node` version skew:** a new CLI refuses by-name mounts against a 2.15.x `layr-node` daemon (even for raw images) until the DaemonSet is upgraded or `--tree-id` is passed.
- In `integrations/github-action`, `mode: save` publishes trees (`--format tree`), so `mode: mount` for build caches falls back gracefully from `node-erofs` to verified streaming `fetch-warm` (`backend=peer` or `backend=s3`).

## Linux `< 6.6` live FUSE lines (intentional behavior change)

- Writable Linux FUSE3 lines now strictly require kernel `FUSE_DIRECT_IO_ALLOW_MMAP` (Linux 6.6+) so rejected writes and shared mappings cannot observe stale page-cache bytes. On kernels older than 6.6, the host starts in `materialized` mode instead of mounting FUSE.
- **Migration on Linux `< 6.6`:** commit (`layr snap -m "<message>"`) or close live FUSE lines before upgrading Layr. If any live FUSE line from 2.15.x remains unmounted after upgrade, `layr host` recovery reports it explicitly in `recovery_errors` with its state directory (`vfs-state/<storage_key>` and `epochs/` upper files) so you can upgrade the kernel, temporarily downgrade Layr to commit the work, or inspect the upper files before closing the line.

## Legacy 2.15.x cache rows

- Clean builds publish under unprefixed `<toolchain>` keys (directly shared with 2.15.x peers); partial builds with pending obligations publish under `v3/<toolchain>`.
- Legacy 2.15.x rows warm automatically on upgrade when sound:
  - Node installs are verified against the workspace lockfile, staged `node_modules` packages, and exact manifest (`package.json` / `pnpm-workspace.yaml`) equality against the cached commit (legacy lockless installs with manifests and legacy rows whose manifests changed go cold intentionally).
  - Multi-output Ninja/GN/Siso caches saved by 2.15.x are typically rebuilt once on upgrade because 2.15.x truncated output mtimes to whole seconds (any two outputs finishing in the same second with distinct nanoseconds collapse ordering and go cold so the cache re-saves with exact nanosecond timestamps; single-output or distinct-second graphs warm directly).
- Set `LAYR_CACHE_LEGACY_ROWS=0` to require v3 sidecar evidence strictly.

## JSON output

- `layr cache stats --json`, `layr sys stats --json`, and MCP `layr_sys_stats` no longer emit `rustc_cache` or `caches.retest_cache_count`. Both were always zero.
- `layr cache sweep --json` preserves `caches: []` alongside `run_state`.
- `layr cache save --json` keeps `saved[]` restricted to published entries (non-null `bytes`/`tree`), reports skipped caches in `skipped[]` (each with an additive `detail` string explaining the cause), reports absent cache directories in `missing[]`, and exits `1` when `saved[]` is empty (also propagated by `layr snap --artifact`).
