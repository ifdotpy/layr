# vcs / lines

**Invariant:** Local lines isolate working edits; `snap --amend` refuses to rewrite commits held by other refs or lines.

```text
[main] --fork--> [topic] --snap--> [head]
                    │                 │
             held by other ref?  amend refused (exit 2)
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `amend_guard` | `amend_refuses_to_rewrite_held_history` | #496: `--amend` (also as `layr commit --amend`) refuses with exit 2 when the head is |
| `amend_guard` | `amend_without_message_preserves_multiline_body_and_trailers` | `snap --amend` without `-m` preserves full multiline messages, trailers, and Change-IDs across paths, deleted dirs, and layers. |
| `apple_double` | `snap_skips_apple_double_sidecars_but_commits_files_named_like_them` | snap skips apple double sidecars but commits files named like them |
| `archive` | `archive_and_restore_are_byte_identical_and_gc_keeps_archived_history` | Archive and restore a clean line and a dirty line (modified, untracked, ignored, staged, |
| `archive` | `archive_policy_is_dry_run_by_default_and_fails_closed` | The policy archives an aged line from `sys sweep`, keeps a line whose only recent change is a |
| `archive` | `archive_refuses_lines_it_cannot_move_safely` | Archive refuses `main`, attached folders, pending updates, legacy FSKit views, linked Git |
| `archive` | `cache_gc_keeps_archived_caches_and_work_slots` | `layr cache gc` keeps the cache entries and the work-slot store of an archived line. |
| `archive` | `crash_between_db_update_and_rename_keeps_objects_and_restores` | A crash after the DB update and before the rename leaves the folder in `lines/`. GC must |
| `archive` | `restore_refuses_a_stray_folder_and_a_tampered_archive` | Restore after a crash adopts `lines/<name>` only when it is the line's own workspace: a plain |
| `archive` | `sweepers_leave_a_project_from_a_newer_layr_alone` | A project database written by a newer Layr may hold roots this binary cannot read. Every |
| `archive` | `tracked_layr_toml_cannot_set_the_archive_policy` | `[lines]` is project-local: a tracked layr.toml cannot set it, even with no local file. |
| `archive` | `undo_is_refused_while_archived_and_works_after_restore` | `undo` refuses while the line it would bring back is archived and works again after restore. |
| `case_rename` | `case_only_rename_is_reported_and_committed` | case only rename is reported and committed |
| `cost_contracts` | `clean_merge_scales_as_o_changed_not_o_tree` | Clean 3-way `merge` scales in O(changed) objects and transactions, independent of tree size |
| `cost_contracts` | `clean_status_reads_zero_file_contents_after_stat_cache_warm` | Clean `status` on a warmed workspace reads zero file contents and writes zero objects or txns. |
| `cost_contracts` | `diff_working_and_rev_scale_as_o_changed_not_o_tree` | Clean `diff`, 1-file dirty `diff`, and revision `diff @^..@` scale as O(dirty/changed), not O(tree). |
| `cost_contracts` | `directory_to_symlink_swap_undo_obeys_cost_contract` | Directory-to-symlink swap followed by `undo` restores the tracked directory cleanly even when |
| `cost_contracts` | `dirty_status_scales_as_o_dirty_not_o_tree` | Dirty `status` with 1 modified file hashes O(1) files as tree size doubles (100 -> 200). |
| `cost_contracts` | `every_public_cli_command_executes_a_real_cost_contract` | Every visible public top-level CLI command executes a real, non-vacuous runtime cost contract. |
| `cost_contracts` | `feature_line_layer_reroute_isolates_siblings_and_undo_restores_layers` | Widening an encrypted layer in `layr.toml` on a feature line isolates sibling lines until |
| `cost_contracts` | `fork_and_close_scale_as_o_1_db_work_with_zero_hashing` | `fork` and `close` do zero content hashing on a warmed workspace, O(1) SQL write transactions, |
| `cost_contracts` | `fork_and_land_preserve_warm_build_cache_and_seeded_stat_cache` | Cache warmth contract: `fork` adopts a warm build cache + seeded `stat_cache` with zero |
| `cost_contracts` | `fork_from_line_reuses_warm_stat_cache` | `fork --from-line` reuses the source line's warm `stat_cache` for pre/post source checks and |
| `cost_contracts` | `fork_seeds_the_new_line_stat_cache` | `fork --from-line` hashes the copy to verify it and seeds the new line's stat cache with those |
| `cost_contracts` | `layer_review_release_trust_daemon_and_sys_obey_cost_contracts` | `layer`, `review`, `release`, `trust`, `daemon`, and `sys` commands obey zero-write read and bounded write budgets. |
| `cost_contracts` | `log_why_and_git_commands_scale_as_o_1_db_opens` | `log` (default, `--path`, `-S`), `why`, and `git` (`show`, `blame`, `stash`, `revert`, `cherry-pick`) scale in O(1) DB opens. |
| `cost_contracts` | `mcp_serve_readonly_session_obeys_zero_write_cost_contract` | `mcp serve` read-only JSON-RPC session executes with zero hashing, zero object writes, and zero SQL write txns. |
| `cost_contracts` | `measure_places_cost_out_before_double_dash_and_rejects_non_layr_cmd` | `--cost-out` is injected before subcommands and `--` so child arguments never swallow it, |
| `cost_contracts` | `nested_cargo_workspace_glob_cache_promotion_rebuilds_zero_units` | Multi-level Cargo workspace globs (`members = ["crates/*/*"]`) keep per-unit input floors so |
| `cost_contracts` | `new_checkpoint_snap_and_status_path_obey_cost_contracts` | `new`, checkpoint `snap` (no `-m`), and `status <path>` obey bounded zero-leak cost contracts. |
| `cost_contracts` | `noop_snap_and_amend_obey_cost_contracts_and_golden` | Clean no-op `snap` writes zero objects/txns, and `snap --amend` after 1 edit hashes O(1) files. |
| `cost_contracts` | `push_and_pull_incremental_scale_as_o_1_db_opens` | Incremental `push` and no-op `pull` against a local bare Git remote scale in O(1) DB opens. |
| `cost_contracts` | `same_heads_checkpoint_rollback_preserves_rerouted_files_and_private_perms` | Same-head checkpoint rollback must survive dirty `layr.toml` re-routing, preserve private |
| `cost_contracts` | `single_file_snap_scales_as_o_dirty_not_o_tree` | Single-file `snap` hashes O(1) files and runs O(1) write transactions as tree size doubles (100 -> 200). |
| `cost_contracts` | `stat_cache_detects_immediate_changes_that_keep_size_and_mtime` | A cached stat never hides a change made right after the scan that cached it: an edit in the |
| `cost_contracts` | `status_radar_fork_and_snap_db_opens_are_constant` | `status`, the overlap radar, `fork` and `snap` open SQLite a fixed number of times: one |
| `cost_contracts` | `status_right_after_writes_hashes_only_dirty_files` | Files written just now are cached by the first scan: the stat cache fences on the filesystem |
| `cost_contracts` | `sys_gc_db_opens_stay_constant_across_history_depth` | `sys gc` opens the SQLite DB a bounded constant number of times independent of commit history |
| `cost_contracts` | `undo_land_and_warm_run_work_obey_cost_contracts` | `undo`, `land` (`--preview` and `--rebase --close`), and warm `run --work` obey bounded cost contracts. |
| `db_concurrency` | `parallel_snap_status_and_radar_never_lock_or_lose_commits` | Parallel `snap`, `status` and radar queries on four lines: every snap lands, each line's |
| `lifecycle` | `native_line_fork_and_close_enforce_dirty_guard_and_cleanup` | `fork` and legacy `line fork` inherit exact head & content; `close` and legacy `line delete` |
| `path_snap` | `e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect` | e2e p2 path snap private layer rebase and readonly gate inspect |
| `undo_scope` | `bare_undo_takes_only_an_op_of_the_current_line` | Bare `layr undo` and MCP `layr_undo` undo only an op of the current line; the op of another line needs its op id. A bare undo keeps its cost contract. |
| `undo_scope` | `stash_ops_are_owned_and_shared_ops_need_an_op_id` | A stash that its own line pushed or popped belongs to that line. Tags, layer routing, a pop into another line and ops that change two lines are shared: they always need `--op`. |
| `undo_scope` | `undo_does_not_blame_an_op_for_a_restored_line` | A line that came back from the archive after an op was not created by it. Undo reports that the lines changed since, and keeps the line. |
| `undo_scope` | `undo_keeps_the_rows_of_other_lines` | An undo rewrites only the row of the line whose head it moves. The epoch, storage id and other state of a sibling can be newer than the op and stay. |
| `undo_scope` | `undo_outside_a_line_needs_a_line_or_an_op_id` | Outside every line a bare undo has no line to check the op against: CLI and MCP refuse it. `-l` or `--op` settles it, and `-l` must name a line that exists. |
| `undo_scope` | `undo_reads_op_logs_without_the_attached_flag` | An op log from a version that did not store `is_attached`: undo of a close restores a line outside its managed folder as attached, and a managed line as managed. |
| `undo_scope` | `undo_refuses_to_drop_a_forked_line_with_edits` | Undo never removes a created line that has edits, with or without `--op`: it points to `layr close`. |
| `undo_scope` | `undo_with_an_op_id_takes_back_a_clean_fork` | `undo --op` takes back a clean fork: its folder goes to the trash, its branch goes, and a bare undo then reaches the op before it. A bare undo of the fork is refused. |
<!-- tests:end -->

## Code

- `crates/layr-core/src/repo.rs`
- `crates/layr-cli/src/cmd_vcs.rs`
