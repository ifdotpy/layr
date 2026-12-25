# workflows / run

**Invariant:** Ephemeral runs pin inputs before waiting, enforce leases/reuse identities, and freeze failed workspaces for inspection.

```text
[worktree] ──freeze──> [run:<id>] ──exec──> [artifacts / logs / freeze-on-fail]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `jobs` | `check_identity_uses_the_selected_config_and_real_environment` | check identity uses the selected config and real environment |
| `jobs` | `empty_checks_cannot_approve_a_merge` | empty checks cannot approve a merge |
| `jobs` | `failed_attempts_keep_only_public_outputs_and_compare_matched_measurements` | failed attempts keep only public outputs and compare matched measurements |
| `jobs` | `mcp_timeouts_reuse_one_waiter_per_run` | mcp timeouts reuse one waiter per run |
| `jobs` | `metric_environment_is_opt_in_and_never_weakens_reuse` | metric environment is opt in and never weakens reuse |
| `jobs` | `reconnect_wait_stream_and_cancel` | reconnect wait stream and cancel |
| `jobs` | `wait_returns_on_completion_and_timeout_keeps_the_run_alive` | wait returns on completion and timeout keeps the run alive |
| `recover` | `a_sibling_config_cannot_hide_work_files` | a sibling config cannot hide work files |
| `recover` | `recover_retained_work_by_id` | recover retained work by id |
| `work_freeze` | `failed_run_freezes_the_executed_workspace_and_keeps_its_log_after_gc` | failed run freezes the executed workspace and keeps its log after gc |
| `work_freeze` | `work_run_pins_input_before_waiting_and_never_certifies_head` | work run pins input before waiting and never certifies head |
| `work_freeze` | `work_run_validates_build_against_the_frozen_inputs` | work run validates build against the frozen inputs |
<!-- tests:end -->

## Code

- `crates/layr-run/src/lib.rs`
- `crates/layr-cli/src/jobs.rs`
