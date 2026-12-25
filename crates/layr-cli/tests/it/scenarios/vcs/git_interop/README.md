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
| `push_and_config` | `e2e_commit_author_config_and_git_branch_push` | e2e commit author config and git branch push |
| `push_and_config` | `e2e_line_git_config_shows_project_remotes_and_git_origin` | e2e line git config shows project remotes and git origin |
| `refs_and_tags` | `git_ref_and_tag_lifecycle` | Create, list, and delete mutable refs while verifying tags remain immutable. |
| `refs_and_tags` | `live_fuse_line_on_main_warns_with_age_and_detach_hint` | Landing `main` while an older FUSE line has `main` checked out preserves HEAD and warns with age plus detach/remount hints. |
| `shared_store` | `branch_names_and_cache_rules_do_not_alias` | branch names and cache rules do not alias |
| `shared_store` | `close_is_local_and_respects_checkout_ownership_and_ref_locks` | close is local and respects checkout ownership and ref locks |
| `shared_store` | `closing_attached_worktree_detaches_only_on_success` | closing attached worktree detaches only on success |
| `shared_store` | `drift_and_foreign_gitfiles_block_land_and_snap` | drift and foreign gitfiles block land and snap |
| `shared_store` | `git_process_count_is_independent_of_siblings` | git process count is independent of siblings |
| `shared_store` | `legacy_project_keeps_standalone_mirrors` | legacy project keeps standalone mirrors |
| `shared_store` | `locked_snap_retries_and_locked_land_recovers_without_losing_staged_content` | locked snap retries and locked land recovers without losing staged content |
| `shared_store` | `offline_volume_keeps_registered_git_and_monitor` | offline volume keeps registered git and monitor |
| `shared_store` | `registered_roots_survive_gc_archive_and_restore` | registered roots survive gc archive and restore |
| `tracking_refs` | `git_push_preserves_transport_url_insteadof_consistently_with_lease_and_fetch` | git push preserves transport url insteadof consistently with lease and fetch |
| `tracking_refs` | `git_tracking_refs_follow_confirmed_branches_without_touching_workspaces` | git tracking refs follow confirmed branches without touching workspaces |
| `tracking_refs` | `rebase_onto_remote_ref_refuses_native_fetch_drift_and_reports_no_op` | Rebase onto `origin/main` refuses when a native `git fetch` moved it past Layr's copy, and says so when there is nothing to replay. |
<!-- tests:end -->

## Code

- `crates/layr-core/src/git.rs`
- `crates/layr-core/src/git_remotes.rs`
