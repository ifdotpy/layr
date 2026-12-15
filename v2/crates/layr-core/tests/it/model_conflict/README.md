# model_conflict

**Invariant:** `merge_3way` obeys algebraic identity and conflict-symmetry laws, agrees byte-for-byte with `git merge-file -p` on mutually clean merges, explicitly resolves disjoint delete+append boundaries cleanly, always conflicts on divergent binary blobs, and `merge_3way_union` deterministically preserves appended lines on non-overlapping edits while rejecting invalid UTF-8.

```text
(base, ours, theirs) ──┬──> layr_core::merge_3way ──> algebraic laws + clean agreement with git
                       ├──> git merge-file -p     ──> isolated differential oracle
                       └──> merge_3way_union      ──> guaranteed union preservation + invalid UTF-8 rejection
```

## Code

- `v2/crates/layr-core/src/conflict.rs`
