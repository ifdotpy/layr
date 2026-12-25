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
| `push_and_config` | `e2e_commit_author_config_and_git_branch_push` | e2e commit author config and git branch push |
| `push_and_config` | `e2e_line_git_config_shows_project_remotes_and_git_origin` | e2e line git config shows project remotes and git origin |
| `refs_and_tags` | `git_ref_and_tag_lifecycle` | Create, list, and delete mutable refs while verifying tags remain immutable. |
| `refs_and_tags` | `live_fuse_line_on_main_warns_with_age_and_detach_hint` | Landing `main` while an older FUSE line has `main` checked out preserves HEAD and warns with age plus detach/remount hints. |
| `tracking_refs` | `git_push_preserves_transport_url_insteadof_consistently_with_lease_and_fetch` | git push preserves transport url insteadof consistently with lease and fetch |
| `tracking_refs` | `git_tracking_refs_follow_confirmed_branches_without_touching_workspaces` | git tracking refs follow confirmed branches without touching workspaces |
| `tracking_refs` | `rebase_onto_remote_ref_refuses_native_fetch_drift_and_reports_no_op` | Rebase onto `origin/main` refuses when a native `git fetch` moved it past Layr's copy, and says so when there is nothing to replay. |
<!-- tests:end -->

## Code

- `crates/layr-core/src/git.rs`
- `crates/layr-core/src/git_remotes.rs`
