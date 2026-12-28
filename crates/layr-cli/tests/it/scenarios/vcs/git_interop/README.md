# vcs / git_interop

**Invariant:** Native `.git/` interop fails closed on Git errors and advances tracking refs only for confirmed branches.

```text
[layr line + .git/] <── alternates / index sync ──> [git CLI / remote]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `dot_git_index` | `closed_line_prunes_mirrored_branch_refs_and_preserves_native_git` | closed line prunes mirrored branch refs and preserves native git |
| `dot_git_index` | `e2e_git_index_sync_fails_closed_on_git_error` | e2e git index sync fails closed on git error |
| `dot_git_index` | `e2e_native_git_head_drift_blocks_run_and_land_with_warning` | e2e native git head drift blocks run and land with warning |
| `dot_git_index` | `e2e_native_line_and_run_expose_dot_git_and_index` | e2e native line and run expose dot git and index |
| `dot_git_index` | `managed_cache_symlinks_excluded_and_snap_lists_files` | Managed cache symlinks stay hidden via `.git/info/exclude` and `layr snap` lists captured files. |
| `from_git_import` | `from_git_bulk_import_writes_one_pack_matching_source_tree_and_files` | `layr new --from-git` copies a whole history (deltified pack, loose objects and an alternate) |
| `migrate_git` | `backfills_missing_storage_ids_only_on_apply` | backfills missing storage ids only on apply |
| `migrate_git` | `branch_exchange_holds_migration_gate` | branch exchange holds migration gate |
| `migrate_git` | `detached_line_survives_migration` | detached line survives migration |
| `migrate_git` | `doctor_detects_interrupted_migration` | doctor detects interrupted migration |
| `migrate_git` | `dry_run_creates_zero_files_with_drifted_native_siblings` | dry run creates zero files with drifted native siblings |
| `migrate_git` | `home_can_move_before_and_after_migration` | home can move before and after migration |
| `migrate_git` | `keep_backup_preserves_original_mirrors` | keep backup preserves original mirrors |
| `migrate_git` | `mid_switch_failure_restores_every_original` | mid switch failure restores every original |
| `migrate_git` | `migration_preserves_hook_selection` | migration preserves hook selection |
| `migrate_git` | `missing_objects_fail_before_publication` | missing objects fail before publication |
| `migrate_git` | `only_git_stores_are_alternates` | only git stores are alternates |
| `migrate_git` | `post_switch_status_failure_restores_all_mirrors` | post switch status failure restores all mirrors |
| `migrate_git` | `preserves_packed_namespace_detached_lines` | A legacy namespace-detached line whose conflicting ref was packed still keeps `layr-detached`. |
| `migrate_git` | `refuses_conflicting_sqlite_stash` | refuses conflicting sqlite stash |
| `migrate_git` | `refuses_dangling_symbolic_refs` | refuses dangling symbolic refs |
| `migrate_git` | `refuses_distinct_tags_on_one_history` | refuses distinct tags on one history |
| `migrate_git` | `refuses_divergent_sqlite_owner` | refuses divergent sqlite owner |
| `migrate_git` | `refuses_foreign_alternates` | refuses foreign alternates |
| `migrate_git` | `refuses_independent_stash_stacks` | refuses independent stash stacks |
| `migrate_git` | `refuses_pending_mounted_and_newer_projects` | refuses pending mounted and newer projects |
| `migrate_git` | `refuses_ref_collisions_and_duplicate_checkout` | refuses ref collisions and duplicate checkout |
| `migrate_git` | `refuses_rewound_owner_even_with_line_history` | refuses rewound owner even with line history |
| `migrate_git` | `refuses_unsafe_metadata_and_linked_worktrees` | refuses unsafe metadata and linked worktrees |
| `migrate_git` | `rejects_divergent_native_branches_and_tags` | rejects divergent native branches and tags |
| `migrate_git` | `rejects_private_ref_collisions_within_one_mirror` | rejects private ref collisions within one mirror |
| `migrate_git` | `rich_migration_survives_both_collectors_and_line_lifecycle` | rich migration survives both collectors and line lifecycle |
| `migrate_git` | `stale_managed_remotes_leave_no_worktree_overrides` | stale managed remotes leave no worktree overrides |
| `migrate_git` | `superseded_owner_tip_after_amend_is_not_native_drift` | superseded owner tip after amend is not native drift |
| `migrate_git` | `wal_recovery_is_reserved_for_project_open` | wal recovery is reserved for project open |
| `push_and_config` | `e2e_commit_author_config_and_git_branch_push` | e2e commit author config and git branch push |
| `push_and_config` | `e2e_line_git_config_shows_project_remotes_and_git_origin` | e2e line git config shows project remotes and git origin |
| `refs_and_tags` | `git_ref_and_tag_lifecycle` | Create, list, and delete mutable refs while verifying tags remain immutable. |
| `refs_and_tags` | `live_fuse_line_on_main_warns_with_age_and_detach_hint` | Landing `main` while an older FUSE line has `main` checked out preserves HEAD and warns with age plus detach/remount hints. |
| `refs_and_tags` | `native_ref_list_and_import_unblocks_close` | List and import native-only Git refs (tags, nested tags, blob tags, unknown history) so `layr close` succeeds. |
| `refs_and_tags` | `native_ref_shared_worktree_readonly_and_symlink_guards` | Shared-git worktree-private refs block `layr close`, listing/dry-run write zero files, and symlinked `.git` is refused. |
| `shared_store` | `branch_names_and_cache_rules_do_not_alias` | branch names and cache rules do not alias |
| `shared_store` | `close_is_local_and_respects_checkout_ownership_and_ref_locks` | close is local and respects checkout ownership and ref locks |
| `shared_store` | `close_repairs_pending_work` | close repairs pending work |
| `shared_store` | `closing_attached_worktree_detaches_only_on_success` | closing attached worktree detaches only on success |
| `shared_store` | `drift_and_foreign_gitfiles_block_land_and_snap` | drift and foreign gitfiles block land and snap |
| `shared_store` | `filtered_cache_paths_leave_worktree_excludes_disabled` | filtered cache paths leave worktree excludes disabled |
| `shared_store` | `force_close_preserves_native_tip_and_handles_missing_metadata` | force close preserves native tip and handles missing metadata |
| `shared_store` | `gc_marks_private_worktree_refs` | gc marks private worktree refs |
| `shared_store` | `git_process_count_is_independent_of_siblings` | git process count is independent of siblings |
| `shared_store` | `import_gitfile_reports_skipped_local_edits` | import gitfile reports skipped local edits |
| `shared_store` | `inherited_excludes_refresh_and_revert_on_clean` | inherited excludes refresh and revert on clean |
| `shared_store` | `land_at_repairs_pending_source` | land at repairs pending source |
| `shared_store` | `land_full_ref_repairs_pending_source` | land full ref repairs pending source |
| `shared_store` | `legacy_project_keeps_standalone_mirrors` | legacy project keeps standalone mirrors |
| `shared_store` | `locked_snap_retries_and_locked_land_recovers_without_losing_staged_content` | locked snap retries and locked land recovers without losing staged content |
| `shared_store` | `nested_ref_survives_detached_fork_and_can_be_pruned` | nested ref survives detached fork and can be pruned |
| `shared_store` | `offline_volume_keeps_registered_git_and_monitor` | offline volume keeps registered git and monitor |
| `shared_store` | `pull_repairs_git_on_next_land` | pull repairs git on next land |
| `shared_store` | `rebase_repairs_pending_work` | rebase repairs pending work |
| `shared_store` | `registered_roots_survive_gc_archive_and_restore` | registered roots survive gc archive and restore |
| `shared_store` | `revert_repairs_pending_work` | revert repairs pending work |
| `shared_store` | `snap_repairs_only_git_after_index_lock` | snap repairs only git after index lock |
| `shared_store` | `staged_content_check_never_runs_worktree_monitor` | staged content check never runs worktree monitor |
| `shared_store` | `undo_after_index_lock_restores_disk_and_git` | undo after index lock restores disk and git |
| `shared_store` | `undo_after_packed_refs_lock_restores_disk_and_git` | undo after packed refs lock restores disk and git |
| `tracking_refs` | `git_push_preserves_transport_url_insteadof_consistently_with_lease_and_fetch` | git push preserves transport url insteadof consistently with lease and fetch |
| `tracking_refs` | `git_tracking_refs_follow_confirmed_branches_without_touching_workspaces` | git tracking refs follow confirmed branches without touching workspaces |
| `tracking_refs` | `rebase_onto_remote_ref_refuses_native_fetch_drift_and_reports_no_op` | Rebase onto `origin/main` refuses when a native `git fetch` moved it past Layr's copy, and says so when there is nothing to replay. |
<!-- tests:end -->

## Code

- `crates/layr-core/src/git.rs`
- `crates/layr-core/src/git_remotes.rs`
- `crates/layr-core/src/git_migrate.rs`
