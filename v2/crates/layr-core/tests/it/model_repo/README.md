# model_repo

**Invariant:** Across arbitrary sequences of writes, deletes, snaps, and undos in a 2-layer repo (`main` + `private`), private-layer files NEVER leak into `main` commits or `pool.git_objects_dir()`, `undo` restores the exact prior `main` head, and `git fsck --strict` stays clean.

```text
[Write(main|private) / Delete / Snap / Undo]* ──> Repo (2 layers)
                                                     ├──> 0 private files in main tree
                                                     ├──> 0 private blobs in git_objects_dir
                                                     └──> git fsck --strict == 0
```

## Code

- `v2/crates/layr-core/src/repo.rs`
- `v2/crates/layr-core/src/layer.rs`
- `v2/crates/layr-core/src/git.rs`
