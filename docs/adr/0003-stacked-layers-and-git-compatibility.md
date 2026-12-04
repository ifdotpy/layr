# ADR-0003: Stacked Source Layers, Independent DAGs, and Zero-Leak Git Compatibility

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Real engineering teams and agent fleets need to version **secrets, environment configs, and private internal notes** directly alongside public source code — with full history, diffs, branching, and rollback — while maintaining **100% compatibility with Git and GitHub** and **mathematically zero leakage** of private content or metadata into public repositories.

Two naive approaches fail:

1. **Untracked `.env` files outside VCS:** Secrets are unversioned, easily lost, and painful to sync across multiple workstations and 10 agent lines.
2. **Composite commit IDs hashing both public and private trees:** Leaks the existence and edit timing of private files to peers without decryption keys, breaks 1-to-1 Git SHA identity, and risks leaking secret descriptions through shared commit messages.

## Decision

### 1. Stacked Transparent Glass Model (`Layer`)

A project's source files are organized as an ordered stack of transparent **Layers** ("stacked glass panes") stored in the same project `meta.sqlite` and `~/.layr/objects/`:

- Every project has a base layer **`main`** (`visibility = public`).
- A project may stack additional layers on top (such as **`private`** or **`team-ops`**) with `visibility = private(key)`.
- File-to-layer ownership is declared declaratively in `layr.toml` / path rules.
- All source layers share identical version-control semantics: universal across operating systems, full history retention, 3-way merge with first-class conflicts, `log`, `diff`, `blame`, and `undo`. **`visibility` is the sole distinguishing property of a `Layer`.**

### 2. Strict One-Way Visibility and Independent Per-Layer Commit DAGs

Layr enforces a strict downward-only information-flow boundary: **an upper layer sees lower layers; a lower layer knows nothing about any upper layer.**

- **Independent DAG per `Layer`:** Each layer maintains its own commit DAG and its own ref namespace (`refs/heads/*` for `main`; `refs/layers/<name>/*` for upper layers).
- **Canonical Git identity on `main`:** Every commit in `Layer("main")` is literally a **canonical Git commit** — its ID is the exact Git commit SHA (`git_oid`), referencing a canonical Git tree that contains **zero** paths from any private layer.
- **End-to-end encrypted upper layers:** Every commit in a `private` layer is encrypted with the layer's symmetric key (wrapped per authorized `Peer` public key; `ADR-0008`). Encryption covers file blobs, tree structures, commit messages, and metadata. A private commit may record an optional downward-only pointer `on_base: git_oid` indicating the base commit it was authored over.
- **Zero-leak guarantee:** `Layer("main")` contains zero bytes, hashes, parent links, timestamps, or ref updates derived from any private layer. Pushing `main` to GitHub or a peer without the `private` key transmits a pure, unmodified Git DAG.

### 3. Commit-Message Leak Guard

When a user or agent edits files in a `Line` (which projects all enabled layers together):

- Edits touching **only `main`** → `layr commit -m "..."` creates a canonical Git commit in `Layer("main")`.
- Edits touching **only `private`** → `layr commit -m "..."` creates an encrypted commit in `Layer("private")`; `Layer("main")` does not move and GitHub receives nothing.
- Edits touching **both `public` and `private` layers simultaneously** → `layr commit` refuses by default to apply a single commit message to both layers, prompting the caller to commit them separately (`--layer main` / `--layer private`). This prevents accidental secret leakage via public commit messages.

### 4. Clean-Room `layr-core` + `gix`

Layr implements its own compact, clean-room VCS core (`layr-core`) tailored natively to stacked layers, local lines, and per-project WAL state — drawing conceptual inspiration from Jujutsu (`jj`) without importing `jj-lib` as a runtime dependency. Reading, writing, packing, and transporting canonical Git objects and wire protocols uses `gix` (`gitoxide`).

## Consequences

- GitHub push/pull and virtual `.git/` exposure (`ADR-0005`) require no history rewriting or heuristic commit-mapping bridge: `Layer("main")` *is* Git.
- Untrusted storage remotes (S3 buckets, cloud backups) can safely store encrypted `private` layer blobs without ever holding decryption keys (zero-knowledge backup).
- Local `Line` state tracks one head pointer per active layer `(main_oid, private_oid, ...)` and rolls back all layer pointers atomically via `layr undo`.

## Rejected Alternatives

- **One nested repository/SQLite DB per layer:** Multiplies locks, breaks atomic cross-layer `undo`, and adds massive operational complexity.
- **Composite commit hash combining `main` and `private`:** Breaks canonical Git SHA equality and leaks private edit timing/metadata to unauthorized peers.
- **Embedding `jj-lib` directly:** Couples Layr's core storage and stacked-layer model to an unstable external internal API not designed for encrypted multi-layer DAGs or LayrFS.
