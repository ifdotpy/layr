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
| `cache_publication` | `a_later_check_replaces_the_roots_it_saves` | A later check replaces the roots it saves and carries the inputs it wrote. |
| `cache_publication` | `a_restored_graph_publishes_for_head_with_its_changed_inputs` | A graph restored from an older commit is published for HEAD, by a check or a manual save, |
| `cache_publication` | `cache_roots_publish_as_one_after_the_last_check` | cache roots publish as one after the last check |
| `cache_publication` | `cache_save_distinguishes_undeclared_caches_from_missing_dirs` | cache save distinguishes undeclared caches from missing dirs |
| `canary_tools` | `real_cargo_and_ninja_warm_cache_relocates_across_lines` | Real `cargo`, `ninja`, and `clang` builds save warm caches and relocate cleanly to forked lines. |
| `canary_tools` | `real_cargo_fork_exact_commit_hits_100pct_fresh_and_edit_recompiles` | Real `cargo` multi-crate workspace with two Cargo caches (`cargo` + `cargo_osr`), |
| `canary_tools` | `real_pnpm_and_npm_lockfile_warm_cache_relocates_across_lines` | Real `pnpm` and `npm` offline installs produce lockfiles + `node_modules` that save, |
| `canary_tools` | `version_gate_rejects_below_floor_cargo_on_relocate` | Runtime enforcement of `adapter.toml` version gates: |
| `evidence` | `a_graph_is_not_published_as_an_image` | A clean zero-obligation graph publishes as an EROFS image; a partial graph carrying pending |
| `evidence` | `a_mount_by_name_needs_a_daemon_that_attaches_only_raw_images` | The client mounts an image by name only from a daemon that advertises `raw_images_by_name`. |
| `evidence` | `a_remounted_overlay_saves_what_it_shows` | overlayfs stat keys outlive a mount: another mount at the same path can show other lower files |
| `evidence` | `a_restore_keeps_an_output_named_like_its_probe` | A restore probes whether a graph directory takes files without touching an output that |
| `evidence` | `an_existing_empty_graph_on_a_read_only_mount_is_read_only` | A restore treats an existing empty graph directory on a read-only mount like a missing one. |
| `evidence` | `dir_input::btrfs` | dir input btrfs |
| `evidence` | `dir_input::fuse` | dir input fuse |
| `evidence` | `dir_input::plain` | dir input plain |
| `evidence` | `dirty_donor::apfs` | dirty donor apfs |
| `evidence` | `dirty_donor::btrfs` | dirty donor btrfs |
| `evidence` | `dirty_donor::fuse` | dirty donor fuse |
| `evidence` | `dirty_donor::overlayfs` | dirty donor overlayfs |
| `evidence` | `dirty_donor::plain` | dirty donor plain |
| `evidence` | `empty_seed::btrfs` | empty seed btrfs |
| `evidence` | `empty_seed::overlayfs` | empty seed overlayfs |
| `evidence` | `empty_seed::plain` | empty seed plain |
| `evidence` | `fuse_donor::fuse` | fuse donor fuse |
| `evidence` | `install_origin::btrfs` | install origin btrfs |
| `evidence` | `install_origin::fuse` | install origin fuse |
| `evidence` | `install_origin::plain` | install origin plain |
| `evidence` | `layr_cc_keeps_raw_arguments_and_cache_sweep_accepts_a_name` | `layr-cc` keeps raw argument bytes, and `layr cache sweep <name> --json` still accepts a name. |
| `evidence` | `legacy_evidence::btrfs` | legacy evidence btrfs |
| `evidence` | `legacy_evidence::fuse` | legacy evidence fuse |
| `evidence` | `legacy_evidence::plain` | legacy evidence plain |
| `evidence` | `live_donor::apfs` | live donor apfs |
| `evidence` | `live_donor::btrfs` | live donor btrfs |
| `evidence` | `live_donor::fuse` | live donor fuse |
| `evidence` | `live_donor::overlayfs` | live donor overlayfs |
| `evidence` | `live_donor::plain` | live donor plain |
| `evidence` | `live_install::btrfs` | live install btrfs |
| `evidence` | `live_install::fuse` | live install fuse |
| `evidence` | `live_install::plain` | live install plain |
| `evidence` | `loop_link::btrfs` | loop link btrfs |
| `evidence` | `loop_link::fuse` | loop link fuse |
| `evidence` | `loop_link::overlayfs` | loop link overlayfs |
| `evidence` | `loop_link::plain` | loop link plain |
| `evidence` | `manual_install::btrfs` | manual install btrfs |
| `evidence` | `manual_install::fuse` | manual install fuse |
| `evidence` | `manual_install::plain` | manual install plain |
| `evidence` | `mounted_save::fuse` | mounted save fuse |
| `evidence` | `moved_dir::btrfs` | moved dir btrfs |
| `evidence` | `moved_dir::fuse` | moved dir fuse |
| `evidence` | `moved_dir::plain` | moved dir plain |
| `evidence` | `no_lock::btrfs` | no lock btrfs |
| `evidence` | `no_lock::fuse` | no lock fuse |
| `evidence` | `no_lock::plain` | no lock plain |
| `evidence` | `npm_link::btrfs` | npm link btrfs |
| `evidence` | `npm_link::fuse` | npm link fuse |
| `evidence` | `npm_link::plain` | npm link plain |
| `evidence` | `pnpm_pinned::btrfs` | pnpm pinned btrfs |
| `evidence` | `pnpm_pinned::fuse` | pnpm pinned fuse |
| `evidence` | `pnpm_pinned::plain` | pnpm pinned plain |
| `evidence` | `pnpm_workspace::btrfs` | pnpm workspace btrfs |
| `evidence` | `pnpm_workspace::fuse` | pnpm workspace fuse |
| `evidence` | `pnpm_workspace::plain` | pnpm workspace plain |
| `evidence` | `put_back::btrfs` | put back btrfs |
| `evidence` | `put_back::overlayfs` | put back overlayfs |
| `evidence` | `put_back::plain` | put back plain |
| `evidence` | `resave_warm::btrfs` | resave warm btrfs |
| `evidence` | `resave_warm::fuse` | resave warm fuse |
| `evidence` | `resave_warm::plain` | resave warm plain |
| `evidence` | `restat_order::btrfs` | restat order btrfs |
| `evidence` | `restat_order::fuse` | restat order fuse |
| `evidence` | `restat_order::plain` | restat order plain |
| `evidence` | `row_mismatch::btrfs` | row mismatch btrfs |
| `evidence` | `row_mismatch::fuse` | row mismatch fuse |
| `evidence` | `row_mismatch::plain` | row mismatch plain |
| `evidence` | `shrinkwrap_gate::btrfs` | shrinkwrap gate btrfs |
| `evidence` | `shrinkwrap_gate::fuse` | shrinkwrap gate fuse |
| `evidence` | `shrinkwrap_gate::plain` | shrinkwrap gate plain |
| `evidence` | `swapped_tool::btrfs` | swapped tool btrfs |
| `evidence` | `swapped_tool::fuse` | swapped tool fuse |
| `evidence` | `swapped_tool::plain` | swapped tool plain |
| `evidence` | `trailing_slash::btrfs` | trailing slash btrfs |
| `evidence` | `trailing_slash::fuse` | trailing slash fuse |
| `evidence` | `trailing_slash::overlayfs` | trailing slash overlayfs |
| `evidence` | `trailing_slash::plain` | trailing slash plain |
| `evidence` | `yarn_alias::btrfs` | yarn alias btrfs |
| `evidence` | `yarn_alias::fuse` | yarn alias fuse |
| `evidence` | `yarn_alias::plain` | yarn alias plain |
| `evidence` | `yarn_quoted::btrfs` | yarn quoted btrfs |
| `evidence` | `yarn_quoted::fuse` | yarn quoted fuse |
| `evidence` | `yarn_quoted::plain` | yarn quoted plain |
| `line_local_lifecycle` | `cache_gc_reachable_preserves_open_lines_and_keeps_max_gb_compat` | `layr cache gc` defaults to reachability mode (keeping every cache reachable from `main` and |
| `line_local_lifecycle` | `external_workspace_caches_survive_reachability_gc` | Saving external `--workspace` caches across commits and running reachability GC preserves aged entries. |
| `line_local_lifecycle` | `fork_reflinks_noop_sdk_cache_isolates_and_close_leaves_zero_orphans` | `layr fork` CoW-reflinks `adapter = "none"` SDK trees (with read-only files and nested subdirs), |
| `line_local_lifecycle` | `land_cache_promotion_fails_closed_on_conflict_and_corrupt_source` | Conflicted lands and corrupt source caches fail closed without overwriting `main`'s working cache. |
| `line_local_lifecycle` | `land_promotes_cargo_and_sdk_caches_and_next_fork_is_100pct_fresh` | `layr land` promotes warm `target/` and `.sdk/` from the feature line into `main` via CoW |
| `line_local_lifecycle` | `workspace_flag_on_registered_line_saves_managed_symlink_cache` | `layr cache save --workspace <line_dir>` invoked from outside recognizes registered Layr lines and managed symlinks. |
| `multi_graph_clock` | `a_fresh_fuse_lower_keeps_an_exact_graph_warm_next_to_an_ancestor` | A fresh FUSE lower gives every source one old time, so the restore skips the source scan. |
| `multi_graph_clock` | `all_restored_graphs_share_one_source_clock` | all restored graphs share one source clock |
| `multi_graph_clock` | `close_after_land_uses_status_ignore_rules` | close after land uses status ignore rules |
| `multi_graph_clock` | `close_cache_owner_and_trash_safety_invariants` | close cache owner and trash safety invariants |
| `multi_graph_clock` | `close_from_inside_cwd_recovers_offline_and_retires_cache_fast` | close from inside cwd recovers offline and retires cache fast |
| `multi_graph_clock` | `each_restored_graph_sees_its_own_unchanged_sources` | Two caches restored from two commits in one fork. A source that changed since one |
| `multi_graph_clock` | `empty_ancestor_cache_does_not_dirty_an_exact_graph` | #486 follow-up: an inherited cache entry with no output files must not keep changed |
| `multi_graph_clock` | `five_cargo_caches_stay_warm_after_unrelated_workspace_symlink_is_committed` | Unrelated workspace symlinks keep all 5 Cargo caches warm while referenced symlinks invalidate only their unit. |
| `multi_graph_clock` | `folders_of_an_ancestor_cache_do_not_dirty_an_exact_graph` | An ancestor graph with outputs in folders, and an exact graph. The restore creates the |
| `multi_graph_clock` | `native_warm_protects_sibling_with_conflicting_non_mtime_declaration` | Warming one cache on a native line must not lower inputs below an unselected sibling whose |
| `multi_graph_clock` | `nested_node_lockfile_invalidates_cached_node_modules` | Nested `node_modules` caches (`web-npm/node_modules`) stay warm across unrelated symlinks and |
| `multi_graph_clock` | `relative_build_graph_survives_restore_and_fork` | relative build graph survives restore and fork |
| `multi_graph_clock` | `run_work_slot_keeps_inherited_changes::apfs` | run work slot keeps inherited changes apfs |
| `multi_graph_clock` | `run_work_slot_keeps_inherited_changes::btrfs` | run work slot keeps inherited changes btrfs |
| `multi_graph_clock` | `run_work_slot_keeps_inherited_changes::fuse` | run work slot keeps inherited changes fuse |
| `multi_graph_clock` | `run_work_slot_keeps_inherited_changes::overlayfs` | run work slot keeps inherited changes overlayfs |
| `multi_graph_clock` | `run_work_slot_keeps_inherited_changes::plain` | run work slot keeps inherited changes plain |
| `multi_graph_clock` | `run_work_slot_warms_repeats_without_touching_source_cache` | Repeated `layr run --work` reuses its isolated per-line `run-work` cache slot (even across |
| `multi_graph_clock` | `siso_relocates_its_own_state_in_the_final_directory` | siso relocates its own state in the final directory |
| `replay` | `a_check_after_an_edit_stays_warm_and_a_build_takes_the_edit` | Cargo checks a program edited to print B after a build of A. The graph is published for B with |
| `replay` | `a_partial_ninja_build_keeps_its_order_and_a_reverted_input_rebuilds` | Ninja regenerates only `gen` after `input` changed to B, then the graph is saved. A fork at B |
| `replay` | `two_graphs_keep_partial_obligations_in_either_restore_order` | Restoring an ancestor graph alongside a partial exact graph must produce the same result |
| `toolchains` | `a_build_from_a_clock_ahead_cannot_hide_source_edits` | a build from a clock ahead cannot hide source edits |
| `toolchains` | `cache_stats_count_parallel_compiler_processes` | cache stats count parallel compiler processes |
| `toolchains` | `compiler_roll_is_cold_until_the_matching_version_returns` | compiler roll is cold until the matching version returns |
| `toolchains` | `external_build_belongs_to_the_clean_git_root` | external build belongs to the clean git root |
| `toolchains` | `moving_a_graph_changes_what_relative_inputs_mean` | moving a graph changes what relative inputs mean |
| `toolchains` | `saved_provenance_applies_to_live_builds_and_manual_warm` | saved provenance applies to live builds and manual warm |
| `toolchains` | `warming_a_graph_keeps_a_physical_cargo_build_out_of_date` | warming a graph keeps a physical cargo build out of date |
| `work_slots` | `gc_slot::btrfs` | gc slot btrfs |
| `work_slots` | `gc_slot::fuse` | gc slot fuse |
| `work_slots` | `gc_slot::plain` | gc slot plain |
| `work_slots` | `held_slot::btrfs` | held slot btrfs |
| `work_slots` | `held_slot::fuse` | held slot fuse |
| `work_slots` | `held_slot::plain` | held slot plain |
| `work_slots` | `legacy_slots::apfs` | legacy slots apfs |
| `work_slots` | `legacy_slots::btrfs` | legacy slots btrfs |
| `work_slots` | `legacy_slots::fuse` | legacy slots fuse |
| `work_slots` | `legacy_slots::overlayfs` | legacy slots overlayfs |
| `work_slots` | `legacy_slots::plain` | legacy slots plain |
| `work_slots` | `queued_slot::btrfs` | queued slot btrfs |
| `work_slots` | `queued_slot::fuse` | queued slot fuse |
| `work_slots` | `queued_slot::plain` | queued slot plain |
| `work_slots` | `slot_link::btrfs` | slot link btrfs |
| `work_slots` | `slot_link::fuse` | slot link fuse |
| `work_slots` | `slot_link::plain` | slot link plain |
| `work_slots` | `slot_moved_dir::btrfs` | slot moved dir btrfs |
| `work_slots` | `slot_moved_dir::fuse` | slot moved dir fuse |
| `work_slots` | `slot_moved_dir::plain` | slot moved dir plain |
| `work_slots` | `slot_overwrite::btrfs` | slot overwrite btrfs |
| `work_slots` | `slot_overwrite::fuse` | slot overwrite fuse |
| `work_slots` | `slot_overwrite::plain` | slot overwrite plain |
| `work_slots` | `slot_swapped_tool::btrfs` | slot swapped tool btrfs |
| `work_slots` | `slot_swapped_tool::fuse` | slot swapped tool fuse |
| `work_slots` | `slot_swapped_tool::plain` | slot swapped tool plain |
<!-- tests:end -->

## Code

- `crates/layr-cache/src/store.rs`
- `crates/layr-cache/src/inputs.rs`
- `crates/layr-cache/src/adapters/mod.rs`
- `crates/layr-cache/src/adapters/origin.rs`
- `crates/layr-cache/src/adapters/registry.rs`
- `crates/layr-run/src/lib.rs`

Replaces: t351, t353
