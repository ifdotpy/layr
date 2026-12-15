# workflows / collab

**Invariant:** `land --preview` never approves or publishes; protected queue lands atomically with `--expect` CAS.

```text
[topic] ──preview──> [dry check]
        ──land────> [gate + CAS --expect + atomic warm-cache]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `full_workflow` | `cli_full_workflow_layers_checkpoints_overlap_retest_queue_and_import_v1` | cli full workflow layers checkpoints overlap retest queue and import v1 |
| `preview` | `preview_checks_combined_changes_and_never_approves_them` | preview checks combined changes and never approves them |
| `protected_queue` | `e2e_expected_target_oid_for_protected_merge_queue_and_git_push` | e2e expected target oid for protected merge queue and git push |
| `review_lifecycle` | `review_subcommand_lifecycle_covers_all_verbs` | Full `layr review` subcommand lifecycle: open, list, show, comment, attach, request-changes, close. |
<!-- tests:end -->

## Code

- `v2/crates/layr-collab/src/lib.rs`
- `v2/crates/layr-cli/src/cmd_collab.rs`
