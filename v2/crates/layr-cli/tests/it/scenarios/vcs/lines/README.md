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
| `path_snap` | `e2e_p2_path_snap_private_layer_rebase_and_readonly_gate_inspect` | e2e p2 path snap private layer rebase and readonly gate inspect |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/repo.rs`
- `v2/crates/layr-cli/src/cmd_vcs.rs`
