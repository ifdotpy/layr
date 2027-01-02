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
| `db_concurrency` | `parallel_snap_status_and_radar_never_lock_or_lose_commits` | Parallel `snap`, `status` and radar queries on four lines: every snap lands, each line's |
| `lifecycle` | `native_line_fork_and_close_enforce_dirty_guard_and_cleanup` | `fork` and legacy `line fork` inherit exact head & content; `close` and legacy `line delete` |
| `path_snap` | `e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect` | e2e p2 path snap private layer rebase and readonly gate inspect |
| `safety_invariants` | `directory_to_symlink_swap_undo_restores_directory_and_refuses_untracked_ancestor` | Directory-to-symlink swap followed by `undo` restores the tracked directory while refusing untracked symlink ancestors. |
| `safety_invariants` | `feature_line_layer_reroute_isolates_siblings_and_undo_restores_layers` | Widening an encrypted layer on a feature line isolates siblings until landed, and `undo` restores routing safely. |
| `safety_invariants` | `nested_cargo_workspace_glob_cache_promotion_rebuilds_zero_units` | Multi-level Cargo workspace globs promote warm caches across `land` -> `fork` with 0 rebuilt units. |
| `safety_invariants` | `same_heads_checkpoint_rollback_preserves_rerouted_files_and_private_perms` | Same-head checkpoint rollback survives dirty `layr.toml` re-routing and preserves `0600` perms. |
| `safety_invariants` | `stat_cache_detects_immediate_changes_that_keep_size_and_mtime` | A cached stat never hides a change made right after the scan that cached it: an edit in the |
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
