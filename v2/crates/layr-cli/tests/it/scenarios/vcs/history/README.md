# vcs / history

**Invariant:** `diff`, `why`/`blame`, and exact reads stay consistent across CLI and MCP surfaces.

```text
[revset / history DAG] ──> diff hunks / why origins / exact reads (CLI == MCP)
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `diff_hunks` | `diff_hunks_match_the_exact_input_across_cli_and_mcp` | diff hunks match the exact input across cli and mcp |
| `exact_reads_why` | `cli_agentic_wave1_exact_reads_who_else_why_and_machine_lease` | cli agentic wave1 exact reads who else why and machine lease |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/history.rs`
- `v2/crates/layr-collab/src/why.rs`
