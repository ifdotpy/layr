#!/bin/bash
# Fast lines (LayrFS on Linux, docs/layrfs-lab.md): the tests that need a layr built with the feature layrfs-fuse
# and a root `layr daemon` of their own. Each test gets a new store and a new daemon; the tests run as a normal
# user with sudo, as on a developer machine. The stores live on a btrfs loop image: the check copy can be in
# memory (/var/tmp on a runner with tmp_in_memory), and the classic lines of the parity tests need btrfs.
#   fast-lines.sh <layr built with --features layrfs-fuse>
# Run as root from the root of the check copy (tools/checks/integration.sh).
set -euo pipefail
test "$(id -u)" = 0
bin=$(realpath "${1:?usage: fast-lines.sh <layr built with layrfs-fuse>}")
test -x "$bin"
tests=(fast-git fast-git-t3 fast-parity fast-parity-more views-layrfs fast-crash fast-sweep fast-upgrade layrfs-handoff)
# LAYR_FAST_USER: an existing user with sudo (a developer machine); without it the check makes layr-fast.
user=${LAYR_FAST_USER:-layr-fast}
base=$(mktemp -d /var/tmp/layr-fast-lines.XXXXXX)
image=$base/btrfs.img mnt=$base/mnt
sudoers=/etc/sudoers.d/layr-fast-lines
socket=$mnt/run/layr.sock

stop_daemon() {
    pkill -f "layr daemon --socket $socket" 2>/dev/null || true
    for _ in $(seq 50); do pgrep -f "layr daemon --socket $socket" > /dev/null || break; sleep 0.1; done
    # LayrFS mounts of the lines, deepest first.
    findmnt -rn -o TARGET | grep "^$mnt/" | sort -r | xargs -r -n1 umount -l 2> /dev/null || true
}
cleanup() {
    stop_daemon
    umount -l "$mnt" 2> /dev/null || true
    rm -rf "$base" "$sudoers"
}
trap cleanup EXIT

if [ -z "${LAYR_FAST_USER:-}" ]; then
    id -u "$user" > /dev/null 2>&1 || useradd -m -s /bin/bash "$user"
    printf '%s ALL=(root) NOPASSWD: ALL\n' "$user" > "$sudoers"
    chmod 440 "$sudoers"
else
    sudoers=/nonexistent/layr-fast-lines
fi
home=$(getent passwd "$user" | cut -d: -f6)
# Under the file size limit of a check (RLIMIT_FSIZE is checks.memory, 8 GiB): 16 GiB failed with "File size
# limit exceeded" (2026-11-30). The tests use well under 1 GiB.
truncate -s 6G "$image"
mkfs.btrfs -q "$image"
mkdir -p "$mnt"
mount -o loop,user_subvol_rm_allowed "$image" "$mnt"
mkdir -p "$mnt/run" "$mnt/tmp"
chmod 755 "$base" "$mnt" "$mnt/run"
chown "$user" "$mnt/tmp"
chmod 755 "$mnt/tmp"
install -m 0755 "$bin" "$mnt/layr"
# A copy of the source that the user can read (the check copy is root's).
src=$mnt/src
mkdir -p "$src"
tar --exclude=./target --exclude=./.git -cf - . | tar -C "$src" -xf -
chmod -R a+rX "$src"

# A check runs with no_new_privs (src/sys.rs check_limits_before_exec), so sudo in a test cannot become root:
# fast-sweep and layrfs-handoff failed with 'The "no new privileges" flag is set' in the integration check
# (2026-11-30). Then each test runs in a transient unit of systemd, which does not inherit the flag.
nnp=$(awk '/^NoNewPrivs:/ {print $2}' /proc/self/status)
if [ "$nnp" = 1 ] && ! { command -v systemd-run && command -v nsenter; } > /dev/null; then
    echo "fast-lines.sh: no_new_privs is set and systemd-run or nsenter is missing: the tests cannot use sudo" >&2
    exit 1
fi
failed=()
for t in "${tests[@]}"; do
    store=$mnt/store-$t
    rm -f "$socket"
    setsid env LAYR_ROOT="$store" "$mnt/layr" daemon --socket "$socket" > /dev/null 2> "$mnt/run/daemon-$t.log" < /dev/null &
    for _ in $(seq 200); do [ -S "$socket" ] && break; sleep 0.05; done
    started=$(date +%s)
    set +e
    path="${LAYR_FAST_PATH:+$LAYR_FAST_PATH:}/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    if [ "$nnp" = 1 ]; then
        # The unit starts in the mount namespace of systemd, which does not see the loop image of a check that
        # runs in its own namespace (every test exited 200, CHDIR, in the integration check): it enters this
        # one first, then becomes the test user.
        systemd-run --quiet --wait --pipe --collect -p RuntimeMaxSec=1800 \
            nsenter --mount=/proc/$$/ns/mnt -- runuser -u "$user" -- env -i HOME="$home" PATH="$path" \
            LAYR="$mnt/layr" LAYR_ROOT="$store" LAYR_SOCKET="$socket" TMPDIR="$mnt/tmp" \
            bash -c "umask 022; cd \"$mnt/tmp\" && exec bash \"$src/tests/$t.sh\"" < /dev/null > "$mnt/run/$t.log" 2>&1
    else
        runuser -u "$user" -- env -i HOME="$home" PATH="$path" \
            LAYR="$mnt/layr" LAYR_ROOT="$store" LAYR_SOCKET="$socket" TMPDIR="$mnt/tmp" \
            bash -c "umask 022; cd \"$mnt/tmp\" && timeout 1800 bash \"$src/tests/$t.sh\"" > "$mnt/run/$t.log" 2>&1
    fi
    rc=$?
    set -e
    echo "$t: exit $rc in $(( $(date +%s) - started )) s"
    if [ "$rc" != 0 ]; then
        failed+=("$t")
        grep -E '^FAIL' "$mnt/run/$t.log" | head -20 | sed 's/^/  /' || true
        tail -20 "$mnt/run/$t.log" | sed 's/^/  | /'
        tail -5 "$mnt/run/daemon-$t.log" | sed 's/^/  daemon: /'
    fi
    stop_daemon
done
if [ ${#failed[@]} -gt 0 ]; then
    echo "fast line tests failed: ${failed[*]}" >&2
    exit 1
fi
echo "fast line tests: ${#tests[@]} passed"
