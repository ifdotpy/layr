# Layr GitHub Action

Thin composite GitHub Action for installing **Layr v2.3+** (with the `layr-cc` compiler wrapper) and warming build caches via either:

- **Instant CoW node mounts** (`layr fork --pod-id ...`) when running on EKS / self-hosted runners with the [`layr-node` DaemonSet](../helm/layr-node/README.md) socket mounted at `/run/layr/api.sock`, or
- **Single-pass streaming cache warm** (`layr cache fetch-warm`) on standard GitHub-hosted runners when `remote` is configured.

Supports **Linux (`x86_64`, `aarch64`)** and **macOS (`darwin-aarch64`)** with mandatory SHA-256 verification against GitHub Releases.

## Inputs

| Input | Default | Description |
|---|---|---|
| `version` | `latest` | Layr release tag (e.g. `v2.5.0`) or `latest`. |
| `project` | `${{ github.event.repository.name }}` | Layr project name exported as `LAYR_PROJECT`. |
| `remote` | `""` | Optional Layr peer (`http://layr-node-peer:7420`) or S3 (`s3://bucket/layr`) remote URL. |
| `mount` | `""` | Comma-separated cache names to mount or warm (e.g. `target-erofs`). |
| `from-state` | `""` | Optional frozen PR `state_id` for cross-pod build-once mounts. |
| `enable-cc` | `false` | Symlink `layr-cc` and export `CC`/`CXX` wrappers. |
| `node-socket` | `/run/layr/api.sock` | Unix socket path of the host `layr-node` daemon. |
| `pod-id` | `${{ github.run_id }}-${{ github.job }}` | Unique pod/job identifier passed to `layr fork --pod-id`. |
| `sweep` | `false` | Deprecated and ignored. Layr no longer prunes Cargo caches before a save. |

### Removed `layr-rustc` wrapper

Layr releases after 2.14.x no longer ship the `layr-rustc` wrapper. An Action pinned to an older tag still downloads the
latest binary by default, and with `enable-rustc: "true"` it sets `RUSTC_WRAPPER=layr-rustc`, so
Cargo fails before it compiles anything. Remove `enable-rustc` from the workflow and unset
`RUSTC_WRAPPER` wherever it names `layr-rustc` (shell profile, job `env`, `build.rustc-wrapper` in
`.cargo/config.toml`), or pin `version` to a 2.14.x release until you have migrated. `layr-cc` for
C/C++ is unchanged. See [docs/removed-cache-features.md](../../docs/removed-cache-features.md) for the other changes.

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

      - uses: ifdotpy/layr/integrations/github-action@v2.5.0
        with:
          version: v2.5.0
          remote: ${{ vars.LAYR_REMOTE_URL }}
          mount: target-erofs
          enable-cc: "true"

      - run: cargo build --workspace
```

### 2. EKS / ARC Runner with `layr-node` DaemonSet (Build-Once Fan-Out)

Mount `/run/layr` as a `hostPath` volume in your runner pod spec, build once in an upstream job, and fan out the frozen `state_id` across parallel test pods in milliseconds:

```yaml
jobs:
  build:
    runs-on: eks-layr
    outputs:
      state-id: ${{ steps.freeze.outputs.state-id }}
    steps:
      - uses: actions/checkout@v4

      - id: layr
        uses: ifdotpy/layr/integrations/github-action@v2.5.0
        with:
          remote: http://layr-node-peer.layr-system.svc:7420
          mount: target-erofs

      - run: cargo test --no-run --workspace

      - id: freeze
        run: |
          STATE_ID="$(layr snap --artifact target --format erofs --remote http://layr-node-peer.layr-system.svc:7420 --json | jq -r '.state_id // .tree_id')"
          echo "state-id=${STATE_ID}" >> "$GITHUB_OUTPUT"

  test:
    needs: build
    runs-on: eks-layr
    strategy:
      matrix:
        shard: [1, 2, 3, 4]
    steps:
      - uses: actions/checkout@v4

      - uses: ifdotpy/layr/integrations/github-action@v2.5.0
        with:
          remote: http://layr-node-peer.layr-system.svc:7420
          mount: target-erofs
          from-state: ${{ needs.build.outputs.state-id }}

      - run: cargo nextest run --partition count:${{ matrix.shard }}/4
```
