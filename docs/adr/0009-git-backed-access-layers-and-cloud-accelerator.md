# ADR-0009: Git-Backed Access Layers and Cloud Accelerator Boundary

- **Status:** Accepted
- **Date:** 2026-12-05

## Context

`ADR-0003` introduced stacked source `Layer`s with independent per-layer commit DAGs and strict downward-only visibility so private content could coexist with a canonical Git `main` layer without leaking into `main`. Initially, only `main` had canonical Git object identity and `git://` transport; every upper layer was end-to-end encrypted (`visibility = private`) and transported exclusively via Layr peers, S3, or `layr-cloud`.

In practice, teams, external clients, and multi-agent workflows have two distinct needs:

1. **Multi-audience folder-level access control inside a single working tree:** Different people, clients, and scoped agents must see different subdirectories of the same logical repository (for example: public base `main`, core-only `internal/**`, customer-specific `clients/acme/**`), while still using a standard Git forge (such as GitHub) for PRs, inline code review, RBAC/SSO, audit trails, rulesets, and `release-please` release PRs.
2. **Zero-knowledge privacy (retained from `ADR-0003`):** Sensitive secrets or personal working notes that must never be stored in plaintext on any third-party Git forge.

Duplicating an entire Git forge inside `layr-cloud` (web code browser, issue tracker, PR UI, account/passkey management, bidirectional Git mirror) adds heavy operational surface area without contributing to Layr's core advantages: instant local CoW lines, cross-platform VFS, unlimited content-addressed build caches, warm runners, and zero-leak stacked layers.

## Decision

### 1. Two Upper-Layer Backing Modes: `git` and `private`

A `Layer` above `main` supports two orthogonal backing modes declared in `layr.toml`:

- **`git` (`visibility = "git"`, backed by a dedicated Git remote):**
  - Stores its own independent **canonical Git commit DAG** (canonical Git `commit`, `tree`, and `blob` objects in `~/.layr/objects/git/`, identified by standard Git SHA-1 OIDs).
  - Owns a declared path namespace (`paths = [...]`) and binds to its own Git remote URL (`remote = "<git-url>"`, e.g. a separate private GitHub repository per access boundary).
  - Access control, RBAC/SSO, PRs, inline reviews, audit logs, and merge policies for that layer are enforced natively by its Git forge.
  - Because every commit is a canonical Git commit containing **only** paths owned by that layer, it pushes to and pulls from its dedicated Git repository with zero history rewriting and zero submodules.
- **`private` (`visibility = "private"`, `ADR-0003`):**
  - End-to-end encrypted (`XChaCha20-Poly1305`) with keys wrapped per authorized `Peer` (`ADR-0008`).
  - Transported solely over `peer://`, `s3://`, or `layr://` (`layr-cloud`), never over `git://`.

`Layer("main")` remains `visibility = "public"` (canonical Git, base of the stack).

### 2. Isolation, Leak Guard, and Graceful Partial Mounting

All stacked layers — whether `public`, `git`, or `private` — preserve the same isolation invariants:

- **Independent DAG per layer:** Each layer maintains its own commit history and refs (`refs/heads/*` for `main`; `refs/layers/<name>/*` locally and `refs/heads/main` on a `git` layer's dedicated remote).
- **Cross-layer Commit-Message Leak Guard:** A working copy may project multiple layers together, but `layr commit` refuses by default when dirty paths span more than one layer, requiring explicit `--layer <name>` selection so commit messages and cross-layer details never leak across access boundaries.
- **Downward-only base pinning (optional):** An upper `git` layer commit may carry an optional `Layr-Base: <main_oid>` commit trailer recording the base `main` commit it was authored against, without mutating `main`.
- **Graceful partial sync and mounting:** When a user, external client, or scoped agent runs `layr clone`, `layr fetch`, or `layr pull` and lacks authorization on one or more `git` (or `private`) layer remotes (HTTP 401/403, SSH auth failure, or missing layer key), Layr records those layers as unauthorized/skipped, emits a clear diagnostic, and materializes **only the authorized layers** cleanly into the unified working copy.

### 3. Per-Project and Per-Layer Remote Scoping

Remotes are scoped to the owning project and layer rather than colliding in a single flat global namespace:

- A project's `layr.toml` may declare per-layer `remote` URLs (`[layers.<name>] remote = "..."`) and per-project `[remotes.<name>]` entries.
- Machine-local overrides (priorities, cache policies, peer URLs, auth) in `~/.layr/config.toml` remain supported and merge cleanly with project-scoped declarations.

### 4. Hybrid Forge + `layr-cloud` Accelerator Boundary

Layr adopts a clear separation of responsibilities between Git forges and `layr-cloud`:

- **Git Forge (GitHub / GitLab / self-hosted Git) owns:** human collaboration UI (PRs, inline code review, Issues, Teams/RBAC/SSO, audit logs, rulesets, and `release-please` release PRs) across both `main` and `git`-backed access layers.
- **`layr-cloud` owns the high-leverage infrastructure Git forges cannot provide:**
  1. **Unlimited Content-Addressed Build & Action Caches:** `layr cache` trees, `layr-cc` compilation cache, and memoized command results (`layr run --memo`) transported via LBP1 binary batching over HTTP/2 + S3/CDN, shared seamlessly across developer machines and CI runners without 10 GB cache caps.
  2. **Zero-Knowledge Encrypted Layers:** Storage and Ed25519 peer-authenticated sync for `private` layers that must not exist on a Git forge.
  3. **Warm Runner Execution & GitHub Check-Run Bridge:** Persistent warm runners (AWS Spot with kept disks, local Linux FUSE3 / macOS FSKit builders) executing `layr run --sandbox` with strict per-job layer scoping (`--layers`), publishing Ed25519-signed check attachments to `layr-cloud` **and** native Check Runs back to GitHub PRs, and pre-warming caches on merge-queue commits prior to merge.
  4. **Two-Phase Release Distribution:** Fast plaintext release hosting (`/p/<project>/release`), `install.sh`, `layr update`, and automated host/runner self-update.

## Consequences

- **Unified tree without submodules:** Developers and agents work in a single directory across multiple access boundaries while every boundary keeps native Git PRs, reviews, and permissions.
- **Zero-compromise CI speed with GitHub UX:** Standard GitHub-hosted runners gain `layr-cc` and `layr cache` acceleration via a thin GitHub Action (`layr-action`); large workloads (`attar`, FSKit, Chromium) dispatch from GitHub PRs to persistent warm Layr runners and report results natively as GitHub Check Runs.
- **Radical simplification of `layr-cloud`:** `layr-cloud` no longer needs to maintain a parallel web code browser, issue tracker, passkey identity provider, or bidirectional Git mirror to deliver multi-audience access control and warm CI.
- **No lock-in:** Because `main` and all `git` layers are canonical Git repositories and Layr's object/sync protocol is open and symmetric (`ADR-0008`), projects can adopt or detach from any Git forge at any time.

## Rejected Alternatives

- **Maintaining a full parallel GitHub clone inside `layr-cloud`:** High ongoing engineering cost for Web UI, auth, issues, PRs, and mirror reconciliation with no differentiation over GitHub.
- **Git submodules for multi-audience folders:** Poor developer and agent UX, detached-HEAD friction, noisy parent-repo pointer commits, and no unified `status`/`diff`/`commit`/overlap-radar across boundaries.
- **Single-repo sparse checkout with server-side path filtering:** Standard Git/GitHub protocols do not support cryptographically enforced per-path read ACLs within a single Git repository.
