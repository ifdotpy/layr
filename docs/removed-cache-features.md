# Removed cache features

This release removes three v2 features that had little use and duplicated other paths.

## `layr-rustc`

The Rust compiler wrapper is gone; `layr-cc` for C/C++ is unchanged. Remove `enable-rustc` from
workflows that use the Layr GitHub Action and unset `RUSTC_WRAPPER` wherever it names
`layr-rustc` (shell profile, job `env`, `build.rustc-wrapper` in `.cargo/config.toml`), or pin the
binary to a 2.15.x release until you have migrated. An Action pinned to an older tag downloads the
latest binary by default, so pinning the Action alone does not help. Cargo otherwise fails before
it compiles anything. Layr does not delete a `layr-rustc` or `layr2-rustc` link that you created; remove it yourself.

## `layr cache retest`

The hidden test-result cache is gone. Use `layr run --memo <name> -- <command>`.

## Cargo sweep

Layr no longer prunes Cargo `target` folders before a save.

- `layr cache save --sweep` and `layr snap --artifact … --sweep` still parse, print a deprecation
  warning on stderr (not under `--json`) and save as usual. The Action's `sweep` input is ignored.
- `layr cache sweep` and `layr sys sweep` take no cache name any more. They remove state left by
  finished runs, for the whole project.

## EROFS build images and by-name mounts

- Evidence-based build caches (Cargo, Ninja/GN/Siso, Node/npm/pnpm/yarn/bun) now save and restore as
  content-addressed trees (`--format tree` / `layr cache save`) rather than EROFS images, because
  images hold no build evidence. `layr snap --artifact … --format erofs` skips those adapters with
  `reason: "image"`.
- By-name `layr node mount` / `layr fork --pod-id` mounts apply only to raw non-evidence images;
  the newest-entry fallback is removed.

## JSON output

- `layr cache stats --json`, `layr sys stats --json` and the MCP tool `layr_sys_stats` no longer
  have `rustc_cache` or `caches.retest_cache_count`.
- `layr cache sweep --json` no longer has `caches`; `run_state` is unchanged.
- `layr cache save --json` entries in `saved[]` may now be `{cache, skipped}` when a cache lacks
  evidence; published entries have nullable `bytes`/`tree` plus `image` and `image_skipped` fields.

Old `layr-rustc` rows in the action cache age out through the normal eviction.
