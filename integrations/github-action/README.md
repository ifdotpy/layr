# Layr GitHub Action

Thin composite GitHub Action for installing **Layr v2.3+** (with the `layr-cc` compiler wrapper) and warming build caches via either:

- **Instant CoW node mounts** (`layr fork --pod-id ...`) for raw (`noop`) images or explicit `--tree-id` mounts when running on EKS / self-hosted runners with the [`layr-node` DaemonSet](../helm/layr-node/README.md) socket mounted at `/run/layr/api.sock`, or
- **Single-pass streaming cache warm** (`layr cache fetch-warm`) on standard GitHub-hosted runners when `remote` is configured.

Supports **Linux (`x86_64`, `aarch64`)** and **macOS (`darwin-aarch64`)** with mandatory SHA-256 verification against GitHub Releases.

## Inputs

| Input | Default | Description |
|---|---|---|
| `version` | `latest` | Layr release tag (e.g. `v2.5.0`) or `latest`. |
| `project` | `${{ github.event.repository.name }}` | Layr project name exported as `LAYR_PROJECT`. |
| `remote` | `""` | Optional Layr peer (`http://layr-node-peer:7420`) or S3 (`s3://bucket/layr`) remote URL. |
| `mount` | `""` | Comma-separated cache names to warm (`target`) or mount (raw non-evidence images). |
| `from-state` | `""` | Optional frozen PR `state_id` for cross-pod build-once mounts. |
| `enable-cc` | `false` | Symlink `layr-cc` and export `CC`/`CXX` wrappers. |
| `enable-rustc` | `false` | Deprecated. Symlinks `layr-rustc` as a transparent passthrough to `rustc` with a warning. |
| `node-socket` | `/run/layr/api.sock` | Unix socket path of the host `layr-node` daemon. |
| `pod-id` | `${{ github.run_id }}-${{ github.job }}` | Unique pod/job identifier passed to `layr fork --pod-id`. |
| `sweep` | `false` | Deprecated and ignored. Layr no longer prunes Cargo caches before a save. |

### Notes on `enable-rustc` and node-erofs build images

- `enable-rustc: "true"` remains accepted for backward compatibility: `layr-rustc` runs as a transparent passthrough to `rustc` (no compiler caching) and prints a deprecation warning. `layr-cc` for C/C++ is unchanged.
- `mode: save` publishes build caches as content-addressed trees (`--format tree`), and `layr-node` attaches only raw (`noop`) images by cache name. When `mode: mount` targets a build cache on a runner with `layr-node`, by-name EROFS mount falls back gracefully to verified streaming warm (`fetch-warm`, setting `backend=peer` or `backend=s3`). Raw images (`cache save-ext4`) and explicit `--tree-id` mounts continue using `backend=node-erofs`. See [docs/removed-cache-features.md](../../docs/removed-cache-features.md) for details.

## Outputs

| Output | Description |
|---|---|
| `version` | Resolved Layr release tag (e.g. `v2.5.0`). |
| `layr-bin` | Absolute path to the installed `layr` binary. |
| `state-id` | Resolved `state_id` / tree identifier from the node mount step. |

## Usage

### 1. Standard GitHub-Hosted Runner (Streaming Cache + Compiler Wrappers)

```yaml
jobs:
  build:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v4

      - uses: ifdotpy/layr/integrations/github-action@v2.15.1
        with:
          remote: ${{ vars.LAYR_REMOTE_URL }}
          mount: target
          enable-cc: "true"

      - run: cargo build --workspace
```

### 2. EKS / ARC Runner with `layr-node` DaemonSet (Build-Once Fan-Out)

Mount `/run/layr` as a `hostPath` volume in your runner pod spec, warm build caches as trees (`mount: target`) or build once and freeze raw artifacts for parallel test pods:

```yaml
jobs:
  build:
    runs-on: eks-layr
    outputs:
      state-id: ${{ steps.freeze.outputs.state-id }}
    steps:
      - uses: actions/checkout@v4

      - id: layr
        uses: ifdotpy/layr/integrations/github-action@v2.15.1
        with:
          remote: http://layr-node-peer.layr-system.svc:7420
          mount: target

      - run: cargo test --no-run --workspace

      - id: freeze
        uses: ifdotpy/layr/integrations/github-action@v2.15.1
        with:
          mode: save
          remote: http://layr-node-peer.layr-system.svc:7420
          target-path: target

  test:
    needs: build
    runs-on: eks-layr
    strategy:
      matrix:
        shard: [1, 2, 3, 4]
    steps:
      - uses: actions/checkout@v4

      - uses: ifdotpy/layr/integrations/github-action@v2.15.1
        with:
          remote: http://layr-node-peer.layr-system.svc:7420
          mount: target

      - run: cargo nextest run --partition count:${{ matrix.shard }}/4
```
