# fs / gc

**Invariant:** Cross-project GC and run-state sweep never delete objects or directories held by live refs, locks, or processes.

```text
[refs + lines + op_log + locks + proc_paths] ──protect──> [ObjectPool / caches]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `cache_gc_sweep` | `sys_gc_and_sweep_preserve_live_lines_and_their_caches` | `layr sys gc` preserves live line refs/objects, and `layr sys sweep` removes only run state. |
<!-- tests:end -->

## Code

- `crates/layr-core/src/repo_gc.rs`
- `crates/layr-core/src/proc_paths.rs`
