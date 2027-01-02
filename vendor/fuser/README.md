# Vendored `fuser` 0.23.0 (Linux sync subset)

Vendored from [`fuser` 0.23.0](https://crates.io/crates/fuser/0.23.0) (MIT, see `LICENSE.md`).
Pruned macOS FSKit/NFSv4 backends, `asynchronous` module, examples, docs, and upstream unit tests.

Layr patches:
- `src/uring.rs`, `src/lib.rs`, `src/channel.rs`, `src/reply.rs`, `src/request.rs`, `src/session.rs`, `src/mnt/mount_options.rs`: Linux FUSE-over-`io_uring` (`Config::uring_payload`).
- `src/mnt/fuse_pure.rs`: non-`CLOEXEC` child socketpair so `fusermount3` uses `posix_spawn`, plus `MSG_CMSG_CLOEXEC` on `/dev/fuse` receive.
- `src/mnt/mod.rs`, `src/session.rs`: `Mount::disarm`, `BackgroundSession::disarm_mount`.
