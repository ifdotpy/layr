#!/bin/bash
# ci:
# `layr gc --dedup` takes the blocks of a read-only cache state as the source (docs/cache-overlays.md,
# "Deduplication"): a build that rewrote a file of the line with the same bytes gets the state's extents back, so
# the line's own copy can go. The report names remapped bytes, not freed ones. btrfs only (FIDEDUPERANGE, FIEMAP).
. "$(dirname "$0")/lib.sh"
[ "$(uname -s)" = Linux ] && [ -z "${LAYR_OVERLAYFS_TEST_ROOT:-}" ] || { echo "$(basename "$0") (btrfs only): 0 passed, 0 failed"; exit 0; }

# The physical address of the first extent of a file (FIEMAP), or "none".
physical() {
    python3 - "$1" <<'EOF'
import fcntl, struct, sys
buf = bytearray(32 + 56)
struct.pack_into("=QQIIII", buf, 0, 0, 2**64 - 1, 1, 0, 1, 0)  # FIEMAP_FLAG_SYNC, one extent
with open(sys.argv[1], "rb") as f:
    fcntl.ioctl(f.fileno(), 0xC020660B, buf, True)
mapped = struct.unpack_from("=QQIIII", buf, 0)[3]
print(struct.unpack_from("=QQQ", buf, 32)[1] if mapped else "none")
EOF
}

sample "$T/src"
echo 'target regenerable cache-portable' > "$T/src/.layrattributes"
echo '/target' >> "$T/src/.gitignore"
l init p --from "$T/src" -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true

mkdir -p target/debug
head -c 65536 /dev/urandom > target/debug/one.o
echo a >> notes.txt
l save -qam built
l save --overlays -q
# The file in the read-only cache state (the overlay project's `states/<id>`).
donor=$(find "$LAYR_ROOT/projects" -path '*/states/*/debug/one.o' | head -1)
ok "the cache state holds the file" test -f "$donor"
eq "the state shares the file's extent" "$(physical target/debug/one.o)" "$(physical "$donor")"

# A build writes the same bytes as a new file (dd reads and writes; cp would clone).
dd if=target/debug/one.o of=target/debug/one.tmp bs=65536 2>/dev/null
mv target/debug/one.tmp target/debug/one.o
sync
case "$(physical target/debug/one.o)" in
    "$(physical "$donor")") FAIL=$((FAIL + 1)); echo "FAIL the rewritten file still shares" ;;
    *) PASS=$((PASS + 1)); echo "PASS the rewritten file has its own extent" ;;
esac

out=$(l gc -n --dedup 2>&1)
has "a dry run names candidates" "would remap up to 64.0 KiB in 1 cache file(s)" "$out"
out=$(l gc --dedup 2>&1); code=$?
eq "gc --dedup works" 0 "$code"
has "the line's copy takes the state's blocks" "remapped 64.0 KiB in 1 cache file(s)" "$out"
sync
eq "the line file maps the state's extent" "$(physical "$donor")" "$(physical target/debug/one.o)"
out=$(l gc --dedup 2>&1)
has "a second run remaps nothing" "remapped 0 B" "$out"

finish
