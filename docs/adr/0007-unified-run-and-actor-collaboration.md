# ADR-0007: Unified `Run` Execution (`--on <peer>`) and Built-in Actor Collaboration

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

When 10+ AI agents and human engineers share one workstation and a LAN cluster of Mac Studios / Linux builders, two workflows happen continuously:

1. **Isolated execution against a commit:** Running ad-hoc experiments, executing required verification checks, bisecting regressions, and offloading heavy builds or platform-specific checks (such as Linux x86_64 builds from a macOS host) to another machine in the LAN. Having separate workspace-preparation code paths for trials, checks, diagnostics, and bisection inevitably causes behavioral drift (for example, cache relocation working in checks while silently failing in ad-hoc trials).
2. **Multi-actor collaboration without SaaS round-trips:** Agents and humans need pull-request-like units (`Change`), automated merge trains (`queue`), CI attestations, code review comments/approvals, release binaries, and UI screenshots locally at millisecond latency — while still synchronizing cleanly with remote peers and an optional external Web UI (`layr-cloud`).

## Decision

### 1. Single Ephemeral Execution Primitive: `Run` (`Workspace::run`)

Every isolated execution in Layr flows through **one** code path, `Workspace::run(commit, layers, cache_policy, sandbox, target_peer)`:

- **Ad-hoc local execution:** `layr run <rev> -- <cmd...>` opens a clean ephemeral `LayrFS` workspace on `<rev>`, inherits and relocates warm `Cache` trees using the exact same logic as `Line`, executes `<cmd>`, streams stdout/stderr, and cleans up.
- **Named verification checks:** `layr run <rev> --check <name>` runs a check defined in `layr.toml`, records a signed `Attachment(kind="check")` on `<rev>`, and optionally captures updated warm `Cache` trees.
- **Bisection:** `layr bisect <good> <bad> -- <cmd...>` is a thin binary-search driver built directly on top of `Workspace::run`.
- **Transparent LAN offload (`--on <peer>`):** `layr run <rev> --on studio-2 -- <cmd...>` sends only the missing content-addressed chunks over LAN HTTP/2 (`ADR-0008`), executes inside a clean `Workspace` on the target peer, streams live stdout/stderr back to the caller, and returns exit status, signed check attestations, and updated warm caches.
- **Linux canonical paths:** On Linux, isolated `Run` workspaces may use unprivileged user/mount namespaces (`CLONE_NEWUSER | CLONE_NEWNS`) to mount every run at a canonical workspace path, guaranteeing zero path-dependent rebuilds even for non-relocatable build tools.

### 2. Local-First Collaboration: `Change` and Automated Merge Queue

- **`Change` is the single collaboration and integration unit:** Identified by its stable `Change-ID` (`ADR-0004`), a `Change` progresses cleanly through `open → queued → merged` (or `closed`), carrying title, description, target ref (`main`), and linked commits. There is no separate "merge request" entity duplicating `Change`.
- **Automated merge queue (`queue`):** Queueing a `Change` (`layr merge --queue` / `layr queue`) enters it into an automated train that rebases onto the current target head, executes required checks via `Workspace::run`, and — on pass — advances the target ref atomically together with the freshly built warm `Cache` (`ADR-0006`).

### 3. Unified Signed Immutable `Attachment` Primitive

In storage, cryptographic signing, and peer synchronization, all facts and artifacts attached to a commit, `Change`, or `Ref` share **one uniform primitive — `Attachment`**:

```text
Attachment {
  id:         ContentHash,
  target:     Commit | Change | Ref,
  kind:       "check" | "review" | "artifact" | "screenshot",
  author:     PeerId,
  signature:  Ed25519Signature,
  payload:    JSON,
  blobs:      [ObjectId],   // stored in ~/.layr/objects/
  created_at: Timestamp,
}
```

- **Storage and sync uniformity:** One SQLite table, one Ed25519 signature verification path, one content-addressed blob pool, and one replication stream handle CI check results (`check`), code reviews and inline comments (`review`), packaged release tarballs/installers (`artifact`), and UI visual captures (`screenshot`).
- **Ergonomic CLI:** Domain commands (`layr checks`, `layr review`, `layr comment`, `layr release`, `layr screenshot`) provide natural human and agent interfaces over their respective `Attachment` kinds.

## Consequences

- Workspace creation, layer stacking, and cache relocation are guaranteed identical across local lines, ad-hoc trials, CI checks, bisection, and remote LAN builds.
- Offloading a build or test to a second Mac Studio or Linux machine requires zero separate CI job definitions — any command works with `--on <peer>`.
- Adding a new artifact or attestation type never requires a new sync protocol or database subsystem.

## Rejected Alternatives

- **Separate subsystems for `try`, `checks`, `probes`, and `bisect`:** Duplicates workspace setup and causes subtle cache-relocation divergence across runners.
- **Separate tables and replication protocols for attestations, reviews, releases, and screenshots:** Multiplies schema, signing, and sync code sixfold for structurally identical immutable signed records.
- **Separate `request` entity alongside `Change`:** Redundant abstraction that fragments review and merge-queue state.
