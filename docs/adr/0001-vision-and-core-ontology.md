# ADR-0001: Vision, Target Workload, and Seven-Concept Ontology

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Software development with fleets of autonomous AI agents changes the operating envelope of version control:

- **Concurrency on one host:** 10 or more agents plus human engineers work simultaneously on the same repository on a single workstation (for example, a 2 TB Mac Studio or Linux builder).
- **Monorepo & build scale:** Repositories combine Rust, JS/TS, native toolchains, and Chromium-scale C++ trees (~400k+ source files, multi-gigabyte `target/` and `out/` directories). Code is generated in seconds; cold builds take hours and block the entire fleet.
- **Local multi-actor coordination:** Agents and humans on the same machine and across a LAN cluster of workstations need branches, verification checks, code reviews, merge queues, and encrypted secrets without round-tripping through an external SaaS forge for every step.
- **Git ecosystem compatibility:** IDEs, build scripts, external collaborators, and GitHub expect standard Git repositories and Git commit SHAs.

Traditional Git breaks under this workload: each `git worktree` duplicates hundreds of thousands of files and loses warm build outputs, `.git` operations stall under concurrent agents, secrets cannot live safely alongside versioned code, and collaboration primitives live exclusively in remote web forges.

## Decision

Layr is an **agent-native, virtual-filesystem-backed version control and local collaboration system** designed around **seven orthogonal concepts**:

1. **`Layer`** — Stacked, versioned source trees ("stacked glass panes"): a public base layer (`main`) plus zero or more encrypted private layers (`private`, `team-ops`, …) with strict one-way visibility (`ADR-0003`).
2. **`Commit`** — Immutable snapshots within each `Layer`'s DAG, with canonical Git commit identity on `main`, working-copy-as-commit ergonomics, first-class conflicts, stable `Change-ID`, and full `op log` / `undo` (`ADR-0003`, `ADR-0004`).
3. **`Ref` & `Line`** — Globally synced named pointers (`Ref`, 1-to-1 with Git `heads/*`, `tags/*`, `stash/*`, `keep/*`) paired with purely local, zero-copy virtual-FS workspaces (`Line`) that cut vertically through the layer stack and warm caches (`ADR-0004`, `ADR-0005`).
4. **`Cache`** — First-class derived build artifacts (content-addressed filesystem trees such as `target/`, `out/`, `node_modules/`, plus optional action/test memoization) indexed by `(commit, os, arch, toolchain)` and propagated atomically on merge (`ADR-0006`).
5. **`Run`** — A single ephemeral workspace execution primitive (`Workspace::run`) for ad-hoc trials, named verification checks, bisection, and transparent remote execution across LAN peers (`--on <peer>`) (`ADR-0007`).
6. **`Change` & `Attachment`** — Local-first collaboration units (`Change`: `open → queued → merged / closed` with an automated merge queue) and unified signed immutable records (`Attachment`) covering check attestations, reviews, comments, release artifacts, and visual captures (`ADR-0007`).
7. **`Peer` & `Remote`** — Cryptographic Ed25519 actor identity decoupled from host OS UIDs, paired with a symmetric remote mesh (`peer://`, `s3://`, `git://`, `layr://`) governed by local machine-relative policies (`ADR-0008`).

### Packaging and Product Boundary

- **Single CLI binary:** All core functionality ships in one self-contained `layr` executable (with multicall invocation when an optional compiler wrapper symlink such as `layr-cc` is installed). Core features never require external plugins.
- **Separation from `layr-cloud`:** `layr-cloud` is a separate product providing hosted AWS storage and a Web UI over the exact same `Remote` protocol. Layr works at full fidelity offline and across a private LAN cluster of Mac Studios and Linux builders without any cloud dependency.
- **Cross-platform support:** First-class support for macOS, Linux (including WSL2), and Windows.

### Explicit Non-Goals

- Layr does **not** replace native build systems (`cargo`, `ninja`, `gn`, `npm`); it makes existing build systems fast and shareable across concurrent lines.
- Layr does **not** rely on host Unix UIDs, root privileges, or OS-specific filesystem snapshot formats as its data model.
- Layr does **not** include unrelated protocols (such as OCI container registries) or social features (such as emoji reactions) inside the core VCS binary.

## Consequences

- Every feature, table, and CLI command must map cleanly to one of the seven concepts; proposals that duplicate an existing primitive are rejected in favor of generalizing the owning primitive.
- The CLI surface stays compact (~25 intuitive top-level commands) and immediately legible to both humans and LLM agents.
- Local-first operation and Git interoperability are hard invariants, never afterthoughts.
