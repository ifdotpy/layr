# network / sync

**Invariant:** Pushing to a `git://` remote strictly filters private/E2EE layers so private paths and payloads never appear in the remote Git tree or history.
A Layr Cloud remote URL (`<origin>/v2/p/<project>`) that names another project fails before any request.

```text
[main + private layers] ──layr push origin──> [git:// bare remote (main only, 0 private blobs)]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `cloud_project_scope` | `cloud_remote_scoped_to_another_project_fails_before_any_request` | A Layr Cloud remote URL scoped to another project (`.../v2/p/<other>`) fails before any request and names the fix. |
| `v22_peer_costs` | `peer_v22_sync_and_ondemand_cache_cost_contracts` | Peer v2.2 sync enforces O(1) idle pull (304), O(1) 1-line push across 5x history, and batched cache fetch. |
| `zero_leak_push` | `git_remote_push_filters_private_layer_zero_leak` | `layr push` to a `git://` remote filters `private` layers and never leaks private blobs or paths. |
<!-- tests:end -->

## Code

- `crates/layr-net/src/remote.rs`
- `crates/layr-cli/src/cmd_net.rs`
