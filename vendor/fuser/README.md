# Vendored `fuser` 0.23.0 (Linux sync subset)

Vendored from [`fuser` 0.23.0](https://crates.io/crates/fuser/0.23.0) (MIT, see `LICENSE`).
Pruned macOS FSKit/NFSv4 backends, `asynchronous` module, examples, docs, and upstream unit tests.

Layr patches:
- `src/uring.rs`, `src/lib.rs`, `src/channel.rs`, `src/session.rs`: Linux FUSE-over-`io_uring` (`set_uring`).
- `src/mnt/fuse_pure.rs`: non-`CLOEXEC` child socketpair so `fusermount3` uses `posix_spawn`.
- `src/mnt/mod.rs`, `src/session.rs`: `Mount::disarm`, `BackgroundSession::{umount, disarm_mount}`.
