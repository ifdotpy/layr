# caches / workspace

**Invariant:** Warm workspace caches relocate cleanly, share a sound source clock across graphs, and invalidate on toolchain or format changes.

```text
[save cache] ──> [store] ──fork/restore──> [relocate + source clock] ──> [0 rebuilds]
                                                  │
                                    toolchain/format mismatch ──> cold start
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `cache_publication` | `cache_roots_publish_as_one_after_the_last_check` | cache roots publish as one after the last check |
| `canary_tools` | `real_cargo_and_ninja_warm_cache_relocates_across_lines` | Real `cargo`, `ninja`, and `clang` builds save warm caches and relocate cleanly to forked lines. |
| `canary_tools` | `real_pnpm_and_npm_lockfile_warm_cache_relocates_across_lines` | Real `pnpm` and `npm` offline installs produce lockfiles + `node_modules` that save, |
| `canary_tools` | `version_gate_rejects_below_floor_cargo_on_relocate_and_sweep` | Runtime enforcement of `adapter.toml` version gates: |
| `multi_graph_clock` | `all_restored_graphs_share_one_source_clock` | all restored graphs share one source clock |
| `multi_graph_clock` | `close_after_land_uses_status_ignore_rules` | close after land uses status ignore rules |
| `multi_graph_clock` | `close_cache_owner_and_trash_safety_invariants` | close cache owner and trash safety invariants |
| `multi_graph_clock` | `close_from_inside_cwd_recovers_offline_and_retires_cache_fast` | close from inside cwd recovers offline and retires cache fast |
| `multi_graph_clock` | `each_restored_graph_sees_its_own_unchanged_sources` | Two caches restored from two commits in one fork. A source that changed since one |
| `multi_graph_clock` | `empty_ancestor_cache_does_not_dirty_an_exact_graph` | #486 follow-up: an inherited cache entry with no output files must not keep changed |
| `multi_graph_clock` | `five_cargo_caches_stay_warm_after_unrelated_workspace_symlink_is_committed` | Unrelated workspace symlinks keep all 5 Cargo caches warm while referenced symlinks invalidate only their unit. |
| `multi_graph_clock` | `folders_of_an_ancestor_cache_do_not_dirty_an_exact_graph` | An ancestor graph with outputs in folders, and an exact graph. The restore creates the |
| `multi_graph_clock` | `nested_node_lockfile_invalidates_cached_node_modules` | Nested `node_modules` caches (`web-npm/node_modules`) stay warm across unrelated symlinks and |
| `multi_graph_clock` | `relative_build_graph_survives_restore_and_fork` | relative build graph survives restore and fork |
| `multi_graph_clock` | `run_work_slot_warms_repeats_without_touching_source_cache` | Repeated `layr run --work` reuses its isolated per-line `run-work` cache slot (even across |
| `multi_graph_clock` | `siso_relocates_its_own_state_in_the_final_directory` | siso relocates its own state in the final directory |
| `toolchains` | `a_build_from_a_clock_ahead_cannot_hide_source_edits` | a build from a clock ahead cannot hide source edits |
| `toolchains` | `cache_stats_count_parallel_compiler_processes` | cache stats count parallel compiler processes |
| `toolchains` | `compiler_roll_is_cold_until_the_matching_version_returns` | compiler roll is cold until the matching version returns |
| `toolchains` | `external_build_belongs_to_the_clean_git_root` | external build belongs to the clean git root |
| `toolchains` | `moving_a_graph_changes_what_relative_inputs_mean` | moving a graph changes what relative inputs mean |
| `toolchains` | `saved_provenance_applies_to_live_builds_and_manual_warm` | saved provenance applies to live builds and manual warm |
| `toolchains` | `warming_a_graph_keeps_a_physical_cargo_build_out_of_date` | warming a graph keeps a physical cargo build out of date |
<!-- tests:end -->

## Code

- `v2/crates/layr-cache/src/store.rs`
- `v2/crates/layr-cache/src/adapters/mod.rs`
- `v2/crates/layr-cache/src/adapters/registry.rs`

Replaces: t351, t353
