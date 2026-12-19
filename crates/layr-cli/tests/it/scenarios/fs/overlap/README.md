# fs / overlap

**Invariant:** Overlap radar separates sibling dirty edits from unlanded commits and tracks moving merge bases. An unsaved match counts only for paths that differ from the sibling's head, on native and live lines alike; a sibling whose view cannot be read is listed as uncovered.

```text
[line A dirty] <── O(dirty) overlap radar ──> [line B dirty / unlanded]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `live_merge_base` | `stale_overlaps_fold_by_default_and_expand_with_all_overlaps` | Inactive (>7d) siblings fold in `status` unless `--all-overlaps` is passed; fresh edits, dir deletes, or outside-path edits expand them. |
| `live_merge_base` | `status_rechecks_live_paths_and_tracks_the_current_merge_base` | status rechecks live paths and tracks the current merge base |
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
