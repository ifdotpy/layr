# fs / overlap

**Invariant:** Overlap radar separates sibling dirty edits from unlanded commits and tracks moving merge bases. An unsaved match counts only for paths that differ from the sibling's head, on native and live lines alike; a sibling whose view cannot be read is listed as uncovered.

```text
[line A dirty] <── O(dirty) overlap radar ──> [line B dirty / unlanded]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `human_radar` | `human_radar_groups_files_and_shortens_long_lists` | Files that overlap the same lines share one row with at most three names on each side; `--all-overlaps` prints every name and `--json` keeps every path. Two files or three lines print in full. |
| `human_radar` | `many_siblings_split_into_dirty_and_unlanded` | Twenty siblings, half with saved work: every line has exactly one relation, in the order of `--json`. |
| `human_radar` | `many_unchecked_lines_point_to_all_overlaps` | `status` names three lines that it could not check and points to `--all-overlaps` for the rest, also without any overlap row. |
| `human_radar` | `missing_folder_is_not_checked_and_a_lazy_line_is_skipped` | A sibling whose folder is missing is named as not checked, in `status` and `status <path>`. A lazy clone has no files yet, so it is not. |
| `live_merge_base` | `stale_overlaps_fold_by_default_and_expand_with_all_overlaps` | Inactive (>7d) siblings fold in `status` unless `--all-overlaps` is passed; fresh edits, dir deletes, or outside-path edits a line's own scan recorded expand them. |
| `live_merge_base` | `status_rechecks_live_paths_and_tracks_the_current_merge_base` | status rechecks live paths and tracks the current merge base |
| `stale_siblings_cost` | `layr_writes_keep_untrusted_and_unrecorded_records` | Stash pop keeps an unrecorded line unrecorded, and checkpoint rollback keeps the untrusted record its own pre-rollback scan stored: only a trusted scan of the line can vouch for its other files. |
| `stale_siblings_cost` | `stale_sibling_overlaps_cost_only_the_own_line_scan` | `status` decides that overlapping siblings are inactive >7d from their recorded write activity, so it stats only the own line's files however many stale siblings overlap; a sibling with no record stays visible. |
| `stale_siblings_cost` | `stash_pop_and_checkpoint_rollback_reactivate_an_aged_sibling` | Files that `git stash pop` and `undo --checkpoint` write back reactivate an aged sibling, even outside the overlapping path and without a scan of that sibling. |
| `stale_siblings_cost` | `sys_sweep_backfills_activity_so_stale_siblings_fold_again` | Lines from before the activity record show as overlaps with a `layr sys sweep` hint; after the sweep records them (`--dry-run` and `cache sweep` record nothing, an unreadable line stays unrecorded), the stale siblings fold as before the upgrade. |
| `stale_siblings_cost` | `sys_sweep_skips_busy_and_pending_lines` | `sys sweep` leaves a busy line and a line with a pending workspace operation unrecorded, with the reason; a `layr diff` during the pending operation records nothing either. |
| `stale_siblings_cost` | `undo_keeps_untouched_activity_records` | `layr undo` keeps the activity record of lines it leaves alone and clears it for a line whose files it rewrites. |
| `stale_siblings_cost` | `untrusted_activity_stays_visible_and_is_not_rescanned` | A line whose dirty files sit under a symlinked parent records as untrusted, not the time of the file outside the workspace. It stays visible without the sweep hint, `layr undo` keeps the record on it, and `sys sweep` does not scan it again. |
| `touched_not_changed` | `touched_paths_are_not_overlaps::apfs` | touched paths are not overlaps apfs |
| `touched_not_changed` | `touched_paths_are_not_overlaps::btrfs` | touched paths are not overlaps btrfs |
| `touched_not_changed` | `touched_paths_are_not_overlaps::fuse` | touched paths are not overlaps fuse |
| `touched_not_changed` | `touched_paths_are_not_overlaps::overlayfs` | touched paths are not overlaps overlayfs |
| `touched_not_changed` | `touched_paths_are_not_overlaps::plain` | touched paths are not overlaps plain |
| `touched_not_changed` | `unmounted_live_sibling_is_uncovered::fuse` | unmounted live sibling is uncovered fuse |
| `touched_not_changed` | `unreadable_sibling_file_is_uncovered::apfs` | unreadable sibling file is uncovered apfs |
| `touched_not_changed` | `unreadable_sibling_file_is_uncovered::btrfs` | unreadable sibling file is uncovered btrfs |
| `touched_not_changed` | `unreadable_sibling_file_is_uncovered::overlayfs` | unreadable sibling file is uncovered overlayfs |
| `touched_not_changed` | `unreadable_sibling_file_is_uncovered::plain` | unreadable sibling file is uncovered plain |
<!-- tests:end -->

## Code

- `crates/layr-vfs-core/src/overlap.rs`
- `crates/layr-core/src/repo.rs`
- `crates/layr-core/src/history.rs`
