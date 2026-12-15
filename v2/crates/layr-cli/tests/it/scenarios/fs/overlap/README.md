# fs / overlap

**Invariant:** Overlap radar separates sibling dirty edits from unlanded commits and tracks moving merge bases.

```text
[line A dirty] <── O(dirty) overlap radar ──> [line B dirty / unlanded]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `live_merge_base` | `status_rechecks_live_paths_and_tracks_the_current_merge_base` | status rechecks live paths and tracks the current merge base |
<!-- tests:end -->

## Code

- `v2/crates/layr-vfs-core/src/overlap.rs`
- `v2/crates/layr-core/src/repo.rs`
