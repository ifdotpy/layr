# vcs / layers

**Invariant:** Stacked layers (`main`, `private`, `git`, `asset`) preserve strict zero-leak isolation and pin retention.

```text
[main (Git SHA-1)] <── zero leak ── [private (AEAD)] / [git layer] / [asset pins]
```

## Tests

<!-- tests:begin -->
| Module | Test | Description |
|---|---|---|
| `asset_pins` | `cli_v2_6_asset_layer_pins_from_git_and_continuous_remote` | cli v2 6 asset layer pins from git and continuous remote |
| `git_backed_access` | `e2e_git_backed_access_layers_cli_roundtrip_and_partial_clone` | e2e git backed access layers cli roundtrip and partial clone |
<!-- tests:end -->

## Code

- `v2/crates/layr-core/src/layer.rs`
- `v2/crates/layr-core/src/repo.rs`
