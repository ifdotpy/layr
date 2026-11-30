#!/bin/bash
# Linux btrfs counterpart of .github/workflows/ci.yml.
set -euo pipefail
. tools/checks/environment.sh
. tools/checks/steps.sh
test "$(id -u)" = 0
export LAYR_MINIO_BIN=/usr/local/lib/layr-checks/minio
test -x "$LAYR_MINIO_BIN"
command -v helm
modprobe btrfs || true
# Automatic checks run in bubblewrap as the caller; Ubuntu 24.04 blocks the user namespaces it needs.
sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 2>/dev/null || true
cargo build --locked --offline
step "unit tests" cargo test --locked --offline
export LAYR="$PWD/target/debug/layr"
step "shell tests" bash tests/run.sh
# Fast lines (LayrFS on Linux) need the feature layrfs-fuse and a root daemon of their own: they ran on a developer
# machine only, and no check saw a change break them (2026-11-29). The build after the shell tests: it replaces
# target/debug/layr, which they used.
step "fast line build" cargo build --locked --offline --features layrfs-fuse
step "fast line tests" bash tools/checks/fast-lines.sh target/debug/layr
finish_steps
