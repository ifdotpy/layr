# ADR-0004: Git Vocabulary, Working-Copy-as-Commit Ergonomics, and Local Lines

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Both human developers and AI agents carry deeply ingrained fluency in Git terminology (`commit`, `rebase`, `stash`, `cherry-pick`, `revert`, `diff`, `log`, `merge`, `bisect`). Arbitrary renaming creates cognitive friction and causes frequent agent mistakes.

At the same time, Git's underlying workspace mechanics hurt high-velocity agent fleets:

- Mandatory staging (`git add`) causes constant "forgot to stage new file" failures.
- Mid-rebase conflict halts leave worktrees trapped in fragile half-applied states (`.git/REBASE_HEAD`).
- Destructive operations (`reset --hard`, bad rebases, deleted branches) are easy for autonomous agents to trigger and painful to unwind.
- Replicating every local working directory globally pollutes shared repositories with dozens of ephemeral agent folders.

## Decision

### 1. Git Vocabulary Where Git Has the Right Word

Layr retains standard Git command names wherever a Git verb already expresses the operation cleanly:

- `commit`, `rebase`, `stash`, `cherry-pick`, `revert`, `diff`, `log`, `show`, `blame`, `status`, `merge`, `push`, `pull`, `fetch`, `bisect`.

Layr introduces its own terms **only** where the underlying concept is genuinely richer than Git's counterpart:

- `line` (local workspace cutting through layers + warm caches), `layer`, `cache`, `run`, `change`, `queue`, `peer`.

### 2. Working-Copy-as-Commit Ergonomics (Jujutsu-Inspired)

- **Working copy is a live commit (`@`):** Every local `Line` always sits on an active mutable working commit. There is no mandatory `layr add` ceremony: all non-ignored edits in the workspace are automatically tracked in `O(dirty)` via `LayrFS` (`ADR-0005`). `layr commit -m "..."` finalizes the current working commit (or a subset of paths via `layr commit <paths...> -m "..."`) and immediately opens a fresh working commit on top.
- **First-class conflicts in commits:** `merge`, `rebase`, and `cherry-pick` never abort mid-flight leaving a wedged workspace. Conflicted files are recorded directly as structured conflict states inside the resulting commit, allowing agents or merge queues to finish graph operations cleanly and resolve conflicts in normal follow-up edits. Protected refs refuse any commit containing unresolved conflicts.
- **Stable `Change-ID`:** Every logical change carries an immutable `Change-ID` that survives amends, rebases, and history rewrites.
- **Operation log and `undo`:** Every local state mutation (commits, rebases, merges, ref moves, line deletions, layer updates) appends a record to the per-project `op log`. Any mistake by a human or agent is reversed atomically with `layr undo`.
- **Concise revsets:** Read and graph commands accept compact revset expressions (`main..@`, `ancestors(@, 5)`, `conflicts()`, `mine()`).

### 3. Global `Ref` vs Purely Local `Line`

- **`Ref` is the single global pointer primitive:** Branches (`refs/heads/*`), immutable tags (`refs/tags/*`), stashes (`refs/stash/*`), and GC pins (`refs/keep/*`) are all unified under one `Ref` mechanism. Any `Ref` protects its target commit from garbage collection. `layr tag` and `layr stash` are thin ergonomic conveniences over `Ref` (and with working-copy-as-commit, `stash` requires no separate patch-stack engine).
- **`Line` is purely local to the host machine:** A `Line` is a local working directory (a zero-byte `LayrFS` mount projecting the active `Layer` stack + warm `Cache` + virtual `.git/`) bound to a `Ref` or `Change`.
  - Local agent lines never pollute other workstations or remote stores until explicitly pushed as a `Ref` or opened as a `Change`.
  - Lines may be mounted at the default path (`~/.layr/projects/<p>/lines/<name>`) or attached to any fixed path required by external tools (`layr line attach /work/src`).
  - Deleting a line (`layr line delete`) is an instant, purely local operation; lines whose commits are already reachable from `main` delete cleanly without confirmation friction.

### 4. Instant Copy-on-Write `Line Fork`

Because a `Line` consists of a `LayrFS` dirty upper layer plus reflinked `Cache` directories, Layr provides **`layr line fork <src> <dst>`** as a first-class operation:

- Clones a live working line — including uncommitted dirty edits, active layer pointers, and warm `target/`/`out/` build caches — in `< 200 ms` and ~0 additional bytes.
- Enables AI agents and orchestrators to branch parallel solution hypotheses directly from a warm, mid-task state.

## Consequences

- Agents make zero staging mistakes, never leave wedged rebase states, and can safely explore parallel branches via `line fork` and `undo`.
- Remote synchronization and Git bridging become strictly 1-to-1 on `Ref` and `Change` — no global line UUIDs, no stale cross-machine line clutter.
- `status` groups dirty files cleanly by `Layer` and executes in `< 50 ms` regardless of repository size.

## Rejected Alternatives

- **Mandatory `add`/index staging:** High friction for autonomous agents with no real benefit when partial commits can be specified directly by path.
- **Globally replicated `Line` entities with UUIDs:** Leaks ephemeral local agent directories to all peers and creates constant naming/head-availability synchronization hazards.
- **Invented non-Git synonyms (`save`, `replay`, `park`, `pick`, `invert`):** Impairs usability for both humans and LLMs without offering semantic advantages.
