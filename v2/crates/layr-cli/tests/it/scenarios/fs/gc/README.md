# fs / gc

**Invariant:** Cross-project GC and run-state sweep never delete objects or directories held by live refs, locks, or processes.

```text
[refs + lines + op_log + locks + proc_paths] ──protect──> [ObjectPool / caches]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| — | — | No scenarios yet |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/repo_gc.rs`
- `v2/crates/layr-core/src/proc_paths.rs`
