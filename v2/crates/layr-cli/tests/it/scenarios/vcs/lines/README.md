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
| `cost_contracts` | `clean_status_reads_zero_file_contents_after_stat_cache_warm` | Clean `status` on a warmed workspace reads zero file contents and writes zero objects or txns. |
| `cost_contracts` | `measure_places_cost_out_before_double_dash_and_rejects_non_layr_cmd` | `--cost-out` is injected before subcommands and `--` so child arguments never swallow it, |
| `cost_contracts` | `single_file_snap_scales_as_o_dirty_not_o_tree` | Single-file `snap` hashes O(1) files and runs O(1) write transactions as tree size doubles (100 -> 200). |
| `path_snap` | `e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect` | e2e p2 path snap private layer rebase and readonly gate inspect |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/repo.rs`
- `v2/crates/layr-cli/src/cmd_vcs.rs`
