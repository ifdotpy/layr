# workflows / diagnose

**Invariant:** `run --compare`, `run --minimize`, and `bisect` isolate failure-inducing edits deterministically within budget.

```text
[base pass] + [work fail] ──file -> hunk -> line──> [1-minimal reproducer]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `bisect` | `bisect_aborts_like_git_on_failed_probes` | bisect aborts like git on failed probes |
| `experiments` | `a_common_basename_requires_unique_source_evidence` | a common basename requires unique source evidence |
| `experiments` | `a_large_irreducible_change_stops_at_the_budget` | a large irreducible change stops at the budget |
| `experiments` | `a_line_absent_from_the_comparison_base_can_have_an_older_origin` | a line absent from the comparison base can have an older origin |
| `experiments` | `binary_and_mode_changes_stay_whole` | binary and mode changes stay whole |
| `experiments` | `cargo_completion_does_not_hide_malformed_diagnostics` | cargo completion does not hide malformed diagnostics |
| `experiments` | `compare_duplicate_diagnostics_with_line_shifts_and_read_mcp_logs` | compare duplicate diagnostics with line shifts and read mcp logs |
| `experiments` | `diagnostic_samples_are_bounded_but_totals_include_duplicates` | diagnostic samples are bounded but totals include duplicates |
| `experiments` | `file_to_directory_is_inconclusive_and_preserves_reports` | file to directory is inconclusive and preserves reports |
| `experiments` | `identical_generic_methods_do_not_hide_a_new_error` | identical generic methods do not hide a new error |
| `experiments` | `insert_delete_crlf_eof_and_unrelated_build_failure` | insert delete crlf eof and unrelated build failure |
| `experiments` | `intermediate_trials_preserve_declared_tool_setup` | intermediate trials preserve declared tool setup |
| `experiments` | `isolate_only_the_requested_failure_and_preserve_inputs` | isolate only the requested failure and preserve inputs |
| `experiments` | `mcp_exposes_line_evidence_and_resolves_its_why_range` | mcp exposes line evidence and resolves its why range |
| `experiments` | `moved_lines_inherited_from_before_the_base_have_no_new_author` | moved lines inherited from before the base have no new author |
| `experiments` | `moving_an_error_between_same_named_methods_is_not_a_match` | moving an error between same named methods is not a match |
| `experiments` | `moving_an_error_in_a_field_or_multiline_header_is_visible` | moving an error in a field or multiline header is visible |
| `experiments` | `narrow_distant_hunks_and_adjacent_edits_and_report_exact_original_lines` | narrow distant hunks and adjacent edits and report exact original lines |
| `experiments` | `nested_workspace_comparison_uses_repository_paths` | nested workspace comparison uses repository paths |
| `experiments` | `nested_workspace_does_not_pick_a_shadow_file_in_the_package` | nested workspace does not pick a shadow file in the package |
| `experiments` | `one_budget_and_replayed_proof_even_when_line_refinement_fails` | one budget and replayed proof even when line refinement fails |
| `experiments` | `patch_does_not_redirect_a_date_like_filename_to_a_sibling` | patch does not redirect a date like filename to a sibling |
| `experiments` | `rejected_text_pairs_do_not_spend_the_budget_of_later_files` | rejected text pairs do not spend the budget of later files |
| `experiments` | `repeated_delimiters_preserve_the_origin_of_a_fresh_block` | repeated delimiters preserve the origin of a fresh block |
| `experiments` | `repeated_identical_edits_cannot_consume_unbounded_subset_attempts` | repeated identical edits cannot consume unbounded subset attempts |
| `experiments` | `repeated_insertion_does_not_name_the_previous_author` | repeated insertion does not name the previous author |
| `experiments` | `saved_and_unsaved_lines_use_separate_history_even_with_the_same_path` | saved and unsaved lines use separate history even with the same path |
| `experiments` | `saved_merge_origin_marks_the_integrator_like_why` | saved merge origin marks the integrator like why |
| `experiments` | `shared_origins_on_diverged_lines_are_checked_per_span_even_after_a_merge` | shared origins on diverged lines are checked per span even after a merge |
| `experiments` | `sparse_probe_matches_a_fresh_snapshot_relative_to_head` | sparse probe matches a fresh snapshot relative to head |
| `experiments` | `subsets_cannot_concatenate_two_unterminated_lines` | subsets cannot concatenate two unterminated lines |
<!-- tests:end -->

## Code

- `v2/crates/layr-cli/src/experiment/mod.rs`
- `v2/crates/layr-run/src/lib.rs`
