# vcs / merge

**Invariant:** 3-way merge, first-class conflicts, `stop_on_conflicts`, `merge=union`, and stash pop never corrupt workspace state.

```text
[base] ──┬── [ours]   ──┐
         └── [theirs] ──┴──> 3-way / union / stop-on-conflicts
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `direct_merge_conflicts` | `direct_merge_materializes_conflicts_resolves_and_preserves_layer_isolation` | Direct `layr merge <line>` on divergent edits materializes diff3 conflict markers with both |
| `direct_merge_conflicts` | `land_refuses_intermediate_conflicted_commit_in_range` | `layr land` and `layr land --preview` refuse to land a branch whose `base..head` range contains |
| `direct_merge_conflicts` | `log_pickaxe_and_utc_date_output` | `layr log` displays UTC `YYYY-MM-DD` dates in human output and `-S` / `--pickaxe` filters to |
| `rebase_conflicts` | `attached_line_out_of_step_with_its_ref_rebases_back` | #496: the `main` line and `refs/heads/main` hold sibling commits with the same change |
| `rebase_conflicts` | `no_stop_on_conflicts_overrides_the_project_setting` | no stop on conflicts overrides the project setting |
| `rebase_conflicts` | `rebase_drops_a_change_that_the_target_edited_again` | The target holds the line's change and a later edit of the same lines. The rebase drops |
| `rebase_conflicts` | `rebase_stops_on_new_conflicts_only_when_asked` | rebase stops on new conflicts only when asked |
| `stash_pop` | `e2e_p3_stash_pop_restores_working_tree_without_commit` | e2e p3 stash pop restores working tree without commit |
| `union_merge` | `union_merge_attribute_resolves_appends_and_reports_them` | union merge attribute resolves appends and reports them |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/conflict.rs`
- `v2/crates/layr-core/src/repo_merge.rs`
