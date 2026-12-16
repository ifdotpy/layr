# network / sync

**Invariant:** Pushing to a `git://` remote strictly filters private/E2EE layers so private paths and payloads never appear in the remote Git tree or history.

```text
[main + private layers] ──layr push origin──> [git:// bare remote (main only, 0 private blobs)]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `zero_leak_push` | `git_remote_push_filters_private_layer_zero_leak` | `layr push` to a `git://` remote filters `private` layers and never leaks private blobs or paths. |
<!-- tests:end -->

## Code

- `v2/crates/layr-net/src/remote.rs`
- `v2/crates/layr-cli/src/cmd_net.rs`
