# fs / gc

**Invariant:** Cross-project GC and run-state sweep never delete objects or directories held by live refs, locks, or processes.

```text
[refs + lines + op_log + locks + proc_paths] ──protect──> [ObjectPool / caches]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `cache_gc_sweep` | `sys_gc_preserves_live_lines_and_sweep_enforces_cargo_floor` | `layr sys gc` preserves live line refs/objects, and `layr sys sweep` enforces Cargo's >=1.100.0 version floor. |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/repo_gc.rs`
- `v2/crates/layr-core/src/proc_paths.rs`
