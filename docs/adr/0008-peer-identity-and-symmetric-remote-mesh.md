# ADR-0008: Cryptographic `Peer` Identity and Symmetric Relative `Remote` Mesh

- **Status:** Accepted
- **Date:** 2026-12-04

## Context

Layr must seamlessly connect:

- Multiple trusted workstations in a local network (for example, several Mac Studios plus a Linux/WSL builder and a local S3/Garage anchor),
- Laptops moving between home LAN and remote networks,
- External collaborators on their own machines (for whom the owner's LAN/S3 storage is a remote WAN endpoint), and
- Public or private Git repositories (such as GitHub) plus an optional hosted Web UI (`layr-cloud`).

Coupling access control to host Unix UIDs, requiring manual approval rituals before local agents can run checks or enter a merge queue, or hardcoding global "L1 / L2 / L3" server tiers makes adding new machines painful and introduces artificial differences between local clusters and remote peers.

## Decision

### 1. Single Cryptographic Identity: `Peer`

Every actor — a workstation, a human developer, a headless builder, or an agent identity — is represented by **one concept: `Peer`**:

- Identified by an **Ed25519 keypair** and a human-readable name (`studio-1`, `studio-2`, `wsl`, `igor`).
- Authorized via simple declarative capabilities (`read`, `write`, `admin`, `layer:<name>`, `run`).
- **Complete decoupling from host OS UIDs:** Unix UIDs and Windows SIDs are never stored in repository metadata or used for authorization decisions.
- Layer encryption keys for private layers (`ADR-0003`) are wrapped directly to the public keys of authorized `Peer`s.

### 2. Pragmatic Trust Defaults for Trusted Agent Fleets

- **Trusted peers run immediately:** Peers granted `write` or `run` capability can execute checks, submit `Change`s, and enter the merge queue immediately without waiting for a separate manual approval gesture.
- **Protection without bureaucracy:** `layr protect main --check fast` enforces required automated checks and rejects conflicted commits before `main` can advance.
- **Manual approval is explicit opt-in:** `--require-approval` is available when desired (for example, external contributors or release tags), never an implicit gate that stalls a trusted local agent fleet.

### 3. One-Command LAN Cluster Pairing

Connecting a second Mac Studio or Linux builder in the same LAN requires a single exchange:

1. On host A: `layr peer serve` starts the lightweight LAN HTTP/2 endpoint inside `layr-host` (`ADR-0002`), advertises on mDNS/Tailscale, and prints a short single-use pairing code.
2. On host B: `layr peer join <host-or-code> [--layer private]` exchanges Ed25519 keys, configures the remote, and (only when `--layer private` is explicitly granted) transfers the wrapped layer key.

### 4. Unified `Remote` with Symmetric Machine-Relative Policies

All network synchronization — LAN peers, S3/Garage buckets, GitHub, and `layr-cloud` — uses **one `Remote` abstraction** across four transports (`peer://`, `s3://`, `git://`, `layr://`) with **zero hardcoded global server roles**:

- **"Near" vs "Far" is strictly relative to the local machine.** For a Mac Studio on the home LAN, a neighboring Mac Studio and local Garage S3 are near (`1–5 ms`, zero bandwidth cost, equivalent to local NVMe); for an external collaborator, that same S3 bucket or `layr-cloud` endpoint is a far WAN remote.
- Every `Remote` entry in `~/.layr/config.toml` carries three simple local policies:
  - **`priority` (or measured RTT):** Read-through object cascade resolves missing chunks and caches from nearest available to farthest (`local NVMe → LAN peers / local S3 → cloud S3 / layr-cloud`).
  - **`caches = "auto" | "on-demand" | "never"`:** Near LAN peers and local S3 default to `auto` (warm build trees replicate asynchronously in the background after checks/merges without slowing `push`); WAN S3/`layr-cloud` defaults to `on-demand` (avoiding background WAN bills while allowing explicit warm pulls); `git://` remotes are always `never`.
  - **`layers = ["main", ...]`:** `git://` remotes strictly admit only `Layer("main")` (`ADR-0003`). S3 and `layr-cloud` remotes may store encrypted `private` blobs without holding any decryption key (**zero-knowledge storage**).
- Standard Git verbs (`layr push <remote>`, `layr pull <remote>`, `layr fetch <remote>`) work uniformly across all four transports — GitHub is simply a `Remote` of type `git://`, requiring no parallel `git`-prefixed subcommand namespace.

## Consequences

- Adding a new Mac Studio to a local cluster takes one command and immediately unlocks shared objects, warm build caches, and `--on <peer>` execution.
- Laptops seamlessly use fast LAN peers at home and fall back to cloud remotes on the road with no manual mode switching.
- `layr-cloud` requires no bespoke storage protocol: it implements the standard `Remote` contract plus AWS hosting and a Web UI.

## Rejected Alternatives

- **Unix UID + machine-registry + separate person/trust/grant concepts:** High onboarding friction, breaks across macOS/Linux/Windows, and forces constant permission troubleshooting.
- **Hardcoded L1/L2/L3 server tiers in the protocol:** Artificially splits LAN and cloud code paths even though distance and bandwidth cost are purely relative to the client machine.
- **Parallel `layr git push/pull/fetch` command namespace:** Unnecessary duplication once `Layer("main")` uses canonical Git commits and `git://` is a native `Remote` transport.
