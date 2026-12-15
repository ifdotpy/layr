# model_vfs

**Invariant:** `LineVfs` + `EpochManager` + `MetadataJournal` match an in-memory `BTreeMap<String, Vec<u8>>` oracle across arbitrary create/write/unlink/rename/checkpoint/rollback sequences. Across arbitrary byte-truncation of `journal.bin`:
- `MetadataJournal::open_and_replay` always recovers the **exact** surviving prefix of complete CRC32 frames.
- Across checkpointed epoch boundaries (immutable per-epoch upper files), `LineVfs` recovers the exact surviving filename set, `attr.size`, and file contents.
- Within a single un-checkpointed epoch (in-place upper-file writeback), `LineVfs` recovers the exact surviving filename set and journal `attr.size` without panic or corruption; on-disk upper-file bytes reflect writeback until a checkpoint freezes the epoch.

```text
[Write / Unlink / Rename / Checkpoint / Rollback / CrashTruncate+Reopen]*
       ├──> LineVfs + EpochManager + MetadataJournal
       └──> BTreeMap<String, Vec<u8>> reference oracle + exact frame-prefix model
```

## Code

- `v2/crates/layr-vfs-core/src/vfs.rs`
- `v2/crates/layr-vfs-core/src/epoch.rs`
- `v2/crates/layr-vfs-core/src/journal.rs`
