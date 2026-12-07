# `layr-node` Helm Chart

Official Helm chart for deploying the **Layr v2.5+** EKS / CI node daemon (`layr daemon start --role node`), optional `containerd` v2 proxy snapshotter (`--snapshotter`), Prometheus observability, and optional in-cluster Layr peer cache hub (`--role peer`).

Default values are tuned for **Amazon EKS AL2023** instances with local NVMe storage mounted at `/mnt/k8s-disks/0`.

## Quickstart

### 1. Install the Node DaemonSet (Default EKS AL2023)

```sh
helm install layr-node ./integrations/helm/layr-node \
  --namespace layr-system \
  --create-namespace \
  --set node.s3=s3://my-build-cache-bucket/layr
```

### 2. Install with In-Cluster Peer Hub + Prometheus `ServiceMonitor`

Enabling `peerHub.enabled=true` deploys a persistent `StatefulSet` running `layr daemon start --role peer --listen 0.0.0.0:7420 --gc-interval-secs 3600 --prewarm-pool` and automatically wires the node DaemonSet `--peer` flag to the peer hub Service:

```sh
helm upgrade --install layr-node ./integrations/helm/layr-node \
  --namespace layr-system \
  --create-namespace \
  --set peerHub.enabled=true \
  --set peerHub.storage.size=500Gi \
  --set node.s3=s3://my-build-cache-bucket/layr \
  --set node.serviceMonitor.enabled=true \
  --set peerHub.serviceMonitor.enabled=true
```

### 3. Expose `/run/layr` to CI Runner Pods (e.g. GitHub Actions ARC)

Mount `/run/layr` as a `hostPath` volume with `HostToContainer` mount propagation so CI jobs (and [`integrations/github-action`](../../github-action/README.md)) can talk to `/run/layr/api.sock` and access instant CoW mounts:

```yaml
volumeMounts:
  - name: layr-run
    mountPath: /run/layr
    mountPropagation: HostToContainer
volumes:
  - name: layr-run
    hostPath:
      path: /run/layr
      type: Directory
```

## Key Configuration Values

| Value | Default | Description |
|---|---|---|
| `image.repository` | `ghcr.io/ifdotpy/layr` | Container image repository. |
| `image.tag` | `v2.5.0` | Image tag (defaults to `v<appVersion>`). |
| `node.dataRoot` | `/mnt/k8s-disks/0/layr` | Host NVMe path for local chunk/EROFS storage. |
| `node.mountRoot` | `/run/layr/mounts` | Host path for per-pod CoW overlayfs mounts. |
| `node.socketPath` | `/run/layr/api.sock` | Host Unix socket path for `layr fork --pod-id`. |
| `node.blockBackend` | `auto` | Block CoW backend (`auto`, `ublk`, `nbd`, `loop`). |
| `node.snapshotter.enabled` | `true` | Also serve the `containerd` v2 proxy snapshotter. |
| `node.metrics.enabled` | `true` | Serve read-only `/metrics` and `/health` over TCP. |
| `node.metrics.port` | `9108` | Node daemon metrics/health TCP port. |
| `node.serviceMonitor.enabled` | `false` | Create a Prometheus Operator `ServiceMonitor` for node daemons. |
| `node.peer` | `""` | Upstream peer URL (auto-set when `peerHub.enabled=true`). |
| `node.s3` | `""` | Optional S3 cold-tier prefix (`s3://bucket/prefix`). |
| `peerHub.enabled` | `false` | Deploy optional in-cluster peer cache `StatefulSet`. |
| `peerHub.port` | `7420` | Peer hub HTTP/2 + `/metrics` + `/v2/health` port. |
| `peerHub.gcIntervalSecs` | `3600` | Periodic GC interval in seconds. |
| `peerHub.prewarmPool` | `true` | Pass `--prewarm-pool` to warm hot objects at startup. |
| `peerHub.storage.size` | `200Gi` | PersistentVolumeClaim size for the peer object pool. |

## Prometheus & Grafana

### Endpoints

- **Node DaemonSet:** `GET :9108/metrics` (Prometheus text format) and `GET :9108/health` (liveness/readiness). Exposed via the headless Service `<release>-metrics` so Prometheus scrapes every node directly.
- **Peer Hub StatefulSet (optional):** `GET :7420/metrics` and `GET :7420/v2/health`. Exposed via `<release>-peer`.

Set `node.serviceMonitor.enabled=true` (and `node.serviceMonitor.labels` to match your `kube-prometheus-stack` `serviceMonitorSelector`, e.g. `release: kube-prometheus-stack`).

### Exported Metrics & Starter PromQL Queries

**Node Daemon (`:9108/metrics`):**
- `layr_node_chunk_hits_total{tier="ram|nvme|peer|s3"}` — Chunk reads satisfied per cache tier.
- `layr_node_bytes_fetched_total` — Compressed chunk bytes pulled from remote tiers.
- `layr_node_mounts_active` — Active CoW pod mounts on each node.
- `layr_node_hotset_prefetched_chunks_total` — Self-learning hot-set chunks prefetched asynchronously.

**Peer Hub (`:7420/metrics`):**
- `layr_peer_requests_total`, `layr_peer_bytes_sent_total`, `layr_peer_bytes_received_total`
- `layr_peer_action_hits_total`, `layr_peer_action_misses_total`
- `layr_action_cache_hits_total{project}`, `layr_action_cache_misses_total{project}`
- `layr_object_pool_blobs`, `layr_object_pool_bytes`

Example Grafana panels:

```promql
# Local (RAM + NVMe) chunk hit ratio across the cluster
sum(rate(layr_node_chunk_hits_total{tier=~"ram|nvme"}[5m]))
/
clamp_min(sum(rate(layr_node_chunk_hits_total[5m])), 1)

# Remote fetch bandwidth per node (bytes/sec)
rate(layr_node_bytes_fetched_total[5m])

# Peer hub action-cache hit ratio
sum(rate(layr_peer_action_hits_total[5m]))
/
clamp_min(sum(rate(layr_peer_action_hits_total[5m])) + sum(rate(layr_peer_action_misses_total[5m])), 1)
```
