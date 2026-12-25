# vcs / lines

**Invariant:** Local lines isolate working edits; `snap --amend` refuses to rewrite commits held by other refs or lines.

```text
[main] --fork--> [topic] --snap--> [head]
                    │                 │
             held by other ref?  amend refused (exit 2)
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `amend_guard` | `amend_refuses_to_rewrite_held_history` | #496: `--amend` (also as `layr commit --amend`) refuses with exit 2 when the head is |
| `amend_guard` | `amend_without_message_preserves_multiline_body_and_trailers` | `snap --amend` without `-m` preserves full multiline messages, trailers, and Change-IDs across paths, deleted dirs, and layers. |
| `cost_contracts` | `clean_merge_scales_as_o_changed_not_o_tree` | Clean 3-way `merge` scales in O(changed) objects and transactions, independent of tree size |
| `cost_contracts` | `clean_status_reads_zero_file_contents_after_stat_cache_warm` | Clean `status` on a warmed workspace reads zero file contents and writes zero objects or txns. |
| `cost_contracts` | `diff_working_and_rev_scale_as_o_changed_not_o_tree` | Clean `diff`, 1-file dirty `diff`, and revision `diff @^..@` scale as O(dirty/changed), not O(tree). |
| `cost_contracts` | `dirty_status_scales_as_o_dirty_not_o_tree` | Dirty `status` with 1 modified file hashes O(1) files as tree size doubles (100 -> 200). |
| `cost_contracts` | `every_public_cli_command_executes_a_real_cost_contract` | Every visible public top-level CLI command executes a real, non-vacuous runtime cost contract. |
| `cost_contracts` | `fork_and_close_scale_as_o_1_db_work_with_zero_hashing` | `fork` and `close` do zero content hashing on a warmed workspace, O(1) SQL write transactions, |
| `cost_contracts` | `fork_from_line_reuses_warm_stat_cache` | `fork --from-line` reuses the source line's warm `stat_cache` for pre/post source checks and |
| `cost_contracts` | `fork_seeds_the_new_line_stat_cache` | `fork --from-line` hashes the copy to verify it and seeds the new line's stat cache with those |
| `cost_contracts` | `layer_review_release_trust_daemon_and_sys_obey_cost_contracts` | `layer`, `review`, `release`, `trust`, `daemon`, and `sys` commands obey zero-write read and bounded write budgets. |
| `cost_contracts` | `log_why_and_git_commands_scale_as_o_1_db_opens` | `log` (default, `--path`, `-S`), `why`, and `git` (`show`, `blame`, `stash`, `revert`, `cherry-pick`) scale in O(1) DB opens. |
| `cost_contracts` | `mcp_serve_readonly_session_obeys_zero_write_cost_contract` | `mcp serve` read-only JSON-RPC session executes with zero hashing, zero object writes, and zero SQL write txns. |
| `cost_contracts` | `measure_places_cost_out_before_double_dash_and_rejects_non_layr_cmd` | `--cost-out` is injected before subcommands and `--` so child arguments never swallow it, |
| `cost_contracts` | `new_checkpoint_snap_and_status_path_obey_cost_contracts` | `new`, checkpoint `snap` (no `-m`), and `status <path>` obey bounded zero-leak cost contracts. |
| `cost_contracts` | `noop_snap_and_amend_obey_cost_contracts_and_golden` | Clean no-op `snap` writes zero objects/txns, and `snap --amend` after 1 edit hashes O(1) files. |
| `cost_contracts` | `push_and_pull_incremental_scale_as_o_1_db_opens` | Incremental `push` and no-op `pull` against a local bare Git remote scale in O(1) DB opens. |
| `cost_contracts` | `single_file_snap_scales_as_o_dirty_not_o_tree` | Single-file `snap` hashes O(1) files and runs O(1) write transactions as tree size doubles (100 -> 200). |
| `cost_contracts` | `stat_cache_detects_immediate_changes_that_keep_size_and_mtime` | A cached stat never hides a change made right after the scan that cached it: an edit in the |
| `cost_contracts` | `status_radar_fork_and_snap_db_opens_are_constant` | `status`, the overlap radar, `fork` and `snap` open SQLite a fixed number of times: one |
| `cost_contracts` | `status_right_after_writes_hashes_only_dirty_files` | Files written just now are cached by the first scan: the stat cache fences on the filesystem |
| `cost_contracts` | `sys_gc_db_opens_stay_constant_across_history_depth` | `sys gc` opens the SQLite DB a bounded constant number of times independent of commit history |
| `cost_contracts` | `undo_land_and_warm_run_work_obey_cost_contracts` | `undo`, `land` (`--preview` and `--rebase --close`), and warm `run --work` obey bounded cost contracts. |
| `db_concurrency` | `parallel_snap_status_and_radar_never_lock_or_lose_commits` | Parallel `snap`, `status` and radar queries on four lines: every snap lands, each line's |
| `lifecycle` | `native_line_fork_and_close_enforce_dirty_guard_and_cleanup` | `fork` and legacy `line fork` inherit exact head & content; `close` and legacy `line delete` |
| `path_snap` | `e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect` | e2e p2 path snap private layer rebase and readonly gate inspect |
<!-- tests:end -->

## Code

- `crates/layr-core/src/repo.rs`
- `crates/layr-cli/src/cmd_vcs.rs`
