# Architecture Decision Records (ADRs)

This directory owns the foundational architecture decisions and invariants of **Layr**.

## Rules

- Each ADR records **target architecture, intent, invariants, and trade-offs** from first principles.
- ADRs describe **what Layr is and why**, never historical cleanup logs, task lists, or delivery estimates.
- Every material architectural boundary has exactly one owning ADR; link to it instead of duplicating rules.

## Index

| ADR | Title | Owns |
| --- | --- | --- |
| [ADR-0001](0001-vision-and-core-ontology.md) | Vision, Target Workload, and Seven-Concept Ontology | North star, 7 core primitives, binary/cloud boundary, non-goals |
| [ADR-0002](0002-storage-and-daemonless-concurrency.md) | Content-Addressed Storage, Per-Project WAL State, and Daemonless Concurrency | Object pool layout, per-project SQLite WAL, millisecond-transaction invariant, `layr-host` |
| [ADR-0003](0003-stacked-layers-and-git-compatibility.md) | Stacked Source Layers, Independent DAGs, and Zero-Leak Git Compatibility | `Layer` model, one-way visibility, zero-leak encryption, canonical Git SHA, `layr-core` + `gix` |
| [ADR-0004](0004-working-copy-ergonomics-and-local-lines.md) | Git Vocabulary, Working-Copy-as-Commit Ergonomics, and Local Lines | CLI vocabulary, WC-as-commit, conflicts-in-commits, `Change-ID`, `undo`, `Ref` vs local `Line`, `line fork` |
| [ADR-0005](0005-layrfs-deterministic-mtime-and-overlap-radar.md) | Cross-Platform `LayrFS`, Deterministic `mtime`, and `O(1)` Overlap Radar | `layr-vfs-core`, FSKit/FUSE/ProjFS adapters, virtual `.git/`, deterministic `mtime`, live overlap radar |
| [ADR-0006](0006-first-class-build-caches-and-atomic-warm-merge.md) | First-Class Build Caches and Atomic Merge-with-Warm-Cache | `Cache` model, content-addressed build trees, relocation adapters, atomic warm merge, optional `layr-cc`/`run --memo` |
| [ADR-0007](0007-unified-run-and-actor-collaboration.md) | Unified `Run` Execution (`--on <peer>`) and Built-in Actor Collaboration | Ephemeral `Workspace::run`, LAN offload, `Change`, merge queue, unified signed `Attachment` |
| [ADR-0008](0008-peer-identity-and-symmetric-remote-mesh.md) | Cryptographic `Peer` Identity and Symmetric Relative `Remote` Mesh | Ed25519 `Peer` without Unix `uid`, pragmatic trust, 1-command LAN pairing, symmetric `Remote` policies |
| [ADR-0009](0009-git-backed-access-layers-and-cloud-accelerator.md) | Git-Backed Access Layers and Cloud Accelerator Boundary | Multi-audience `git`-backed layers, graceful partial mounting, per-project remotes, hybrid GitHub + `layr-cloud` accelerator boundary |
| [ADR-0010](0010-protocol-v2-2-evolution.md) | Protocol v2.2 Evolution — Incremental Sync, Binary Framing, and Content-Defined Cache Deduplication | `x-layr-proto: 2.2` negotiation, `have`/`common` + sidecar cursors, `LID1`/`LBP1` Kind-3, bounded `zstd`, FastCDC cache chunking, aligned EROFS, concurrent `ublk`, incremental `git://`, S3 CAS |
