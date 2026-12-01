#!/bin/bash
# ci: macos
# End-to-end regression test for Attar single-tier state-bound cache overlays:
# 1. Diff-pull with history=1 (swept parent tree) and skipped intermediate states.
# 2. Intra-file FastCDC chunk reuse on download (4 KiB edit in 16 MiB blob).
# 3. Plain `layr save -m` writes fresh `.layr-times` preserving exact nanosecond mtimes for `ninja -n`.
# 4. Literal `regenerable` paths in `.layrattributes` under an ignored parent dir (`out/`).
# 5. Single-line `layr line move main <canon>` + `layr pull` updates location-bound caches in place.
# 6. `cache.local-limit` protects active live head caches with actionable warning, and cross-volume
#    `line move` fails early with a clear same-volume reflink diagnostic.
. "$(dirname "$0")/lib.sh"
[ "$(id -u)" != 0 ] || { echo "$(basename "$0") (not as root): 0 passed, 0 failed"; exit 0; }
command -v ninja >/dev/null 2>&1 || { echo "$(basename "$0") (no ninja): 0 passed, 0 failed"; exit 0; }

STORE1=$T/store1
STORE2=$T/store2
REMOTE_DIR=$T/remote
REMOTE_URL="file://$REMOTE_DIR"
CANON=$T/canon-src
CANON_S1=$T/canon-src-s1
CANON_S2=$T/canon-src-s2
mkdir -p "$REMOTE_DIR"

l1() { LAYR_ROOT=$STORE1 "$LAYR" "$@"; }
l2() { LAYR_ROOT=$STORE2 LAYR_PAPER_KEY_FILE="$T/paper.txt" "$LAYR" "$@"; }
sha256_file() { python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"; }
dev_of() { python3 -c 'import os,sys; print(os.stat(sys.argv[1]).st_dev)' "$1"; }

# --- Setup Store 1 with literal regenerable path under ignored `out/` ---
mkdir -p "$T/init-src/src"
cat > "$T/init-src/.gitignore" <<'EOF'
out/
EOF
cat > "$T/init-src/.layrattributes" <<'EOF'
out/test-out regenerable cache-location-bound
EOF
cat > "$T/init-src/src/a.txt" <<'EOF'
version 1
EOF
cat > "$T/init-src/src/b.txt" <<'EOF'
constant input
EOF

l1 init proj --from "$T/init-src" -q >/dev/null
l1 -C "$STORE1/projects/proj/lines/main" protect main --remove >/dev/null 2>&1 || true
l1 -C "$STORE1/projects/proj/lines/main" remote add origin "$REMOTE_URL" --paper-key-out "$T/paper.txt" >/dev/null

# Move Store 1's single `main` line to the canonical path `$CANON`.
l1 -C "$STORE1/projects/proj" line move main "$CANON" >/dev/null
eq "Store 1 main moved to canonical path" 0 "$?"

# Verify Fix 4: `out/test-out` under ignored `out/` is initialized & recognized as a cache.
mkdir -p "$CANON/out/test-out"
cat > "$CANON/out/test-out/build.ninja" <<EOF
rule copy_stamp
  command = cp \$in \$out

build $CANON/out/test-out/a.out: copy_stamp $CANON/src/a.txt
build $CANON/out/test-out/b.out: copy_stamp $CANON/src/b.txt
EOF
ninja -C "$CANON/out/test-out" >/dev/null
eq "initial ninja build succeeds" 0 "$?"

# Create a 16 MiB incompressible blob inside the cache.
python3 - "$CANON/out/test-out/big.bin" <<'PY'
import hashlib, sys
# Deterministic pseudo-random 16 MiB blob (incompressible)
out = bytearray(16 << 20)
seed = b"layr-attar-cache-test-seed"
pos = 0
i = 0
while pos < len(out):
    h = hashlib.sha256(seed + i.to_bytes(8, "little")).digest()
    take = min(len(h), len(out) - pos)
    out[pos:pos+take] = h[:take]
    pos += take
    i += 1
with open(sys.argv[1], "wb") as f:
    f.write(out)
PY
BIG1_SHA=$(sha256_file "$CANON/out/test-out/big.bin")

# Plain `layr save -m` (Fix 3) must save the cache overlay WITH fresh `.layr-times`.
echo "build 1" > "$CANON/src/note.txt"
l1 -C "$CANON" add src/note.txt >/dev/null
l1 -C "$CANON" save -m "build 1" >/dev/null
eq "plain save -m succeeds with literal cache under ignored out/" 0 "$?"
ok ".layr-times written by plain save -m" test -f "$CANON/out/test-out/.layr-times"

# Enforce history=1 (history=last) on the cache overlay before pushing!
OVL=$(l1 -C "$CANON" overlay list | awk '/out\/test-out/ {print $1; exit}')
ok "cache overlay created for out/test-out ($OVL)" test -n "$OVL"
l1 -C "$CANON" overlay set "$OVL" --history 1 >/dev/null

l1 -C "$CANON" push origin >/dev/null
eq "initial push to remote succeeds" 0 "$?"

# --- Store 2 clones, moves single `main` line to `$CANON`, and runs `layr pull origin` (Fix 5) ---
mv "$CANON" "$CANON_S1"
l2 clone "$REMOTE_URL" proj >/dev/null
eq "Store 2 clone succeeds" 0 "$?"
l2 -C "$STORE2/projects/proj/lines/main" protect main --remove >/dev/null 2>&1 || true
l2 -C "$STORE2/projects/proj" line move main "$CANON" >/dev/null
eq "Store 2 main moved to canonical path" 0 "$?"

out=$(l2 -C "$CANON" pull origin 2>&1); rc=$?
echo "info: initial pull output: $out" >&2
eq "Store 2 single-line pull succeeds" 0 "$rc"
ok "location-bound cache materialized on single main line" test -f "$CANON/out/test-out/big.bin"
eq "Store 2 big.bin matches Store 1" "$BIG1_SHA" "$(sha256_file "$CANON/out/test-out/big.bin")"
ninja_out=$(ninja -C "$CANON/out/test-out" -n 2>&1)
has "ninja -n after initial pull is clean (Fix 3 + Fix 5)" "ninja: no work to do." "$ninja_out"

# Swap back to Store 1 at `$CANON`.
mv "$CANON" "$CANON_S2"
mv "$CANON_S1" "$CANON"

# --- Fix 1: 1-file edit + skipped intermediate states with history=1 (swept parent trees!) ---
for n in 2 3 4; do
    sleep 0.05
    echo "version $n" > "$CANON/src/a.txt"
    ninja -C "$CANON/out/test-out" >/dev/null
    l1 -C "$CANON" add src/a.txt >/dev/null
    l1 -C "$CANON" save -m "build $n" >/dev/null
    l1 -C "$CANON" push origin >/dev/null
done

mv "$CANON" "$CANON_S1"
mv "$CANON_S2" "$CANON"

out=$(l2 -C "$CANON" pull origin 2>&1); rc=$?
eq "Store 2 pull after skipped states with history=1 succeeds" 0 "$rc"
bytes1=$(python3 -c 'import re,sys; m=re.search(r"pull:.*?(\d+)\s+bytes", sys.stdin.read()); print(m.group(1) if m else -1)' <<<"$out")
echo "info: history=1 skipped-states 1-file edit pull wire bytes: $bytes1" >&2
ok "diff-pull with history=1 + skipped states downloads >0 and < 512 KiB (got $bytes1 bytes)" test "$bytes1" -gt 0 -a "$bytes1" -lt 524288
eq "updated cache file materialized" "version 4" "$(cat "$CANON/out/test-out/a.out")"
ninja_out=$(ninja -C "$CANON/out/test-out" -n 2>&1)
has "ninja -n after skipped-state diff-pull is clean" "ninja: no work to do." "$ninja_out"

# --- Fix 2: 4 KiB mutation inside 16 MiB blob downloads only delta pack (< 600 KiB) ---
mv "$CANON" "$CANON_S2"
mv "$CANON_S1" "$CANON"

sleep 0.05
python3 - "$CANON/out/test-out/big.bin" <<'PY'
import sys
with open(sys.argv[1], "r+b") as f:
    f.seek(8 << 20)
    data = bytearray(f.read(4096))
    for i in range(len(data)):
        data[i] ^= 0x5A
    f.seek(8 << 20)
    f.write(data)
PY
BIG2_SHA=$(sha256_file "$CANON/out/test-out/big.bin")
echo "version 5" > "$CANON/src/a.txt"
ninja -C "$CANON/out/test-out" >/dev/null
l1 -C "$CANON" add src/a.txt >/dev/null
l1 -C "$CANON" save -m "mutate 4k in 16m blob" >/dev/null
l1 -C "$CANON" push origin >/dev/null

mv "$CANON" "$CANON_S1"
mv "$CANON_S2" "$CANON"

out=$(l2 -C "$CANON" pull origin 2>&1); rc=$?
eq "Store 2 pull after 4 KiB mutation in 16 MiB blob succeeds" 0 "$rc"
bytes2=$(python3 -c 'import re,sys; m=re.search(r"pull:.*?(\d+)\s+bytes", sys.stdin.read()); print(m.group(1) if m else -1)' <<<"$out")
echo "info: 4 KiB mutation in 16 MiB blob pull wire bytes: $bytes2" >&2
ok "intra-file FastCDC chunk reuse downloads >0 and < 600 KiB (got $bytes2 bytes)" test "$bytes2" -gt 0 -a "$bytes2" -lt 614400
eq "mutated 16 MiB blob matches bit-for-bit" "$BIG2_SHA" "$(sha256_file "$CANON/out/test-out/big.bin")"
ninja_out=$(ninja -C "$CANON/out/test-out" -n 2>&1)
has "ninja -n after 4 KiB blob mutation pull is clean" "ninja: no work to do." "$ninja_out"

# --- Fix 5b: `layr pull` also updates cache overlays when ONLY a newer cache state arrived (source head unchanged!) ---
mv "$CANON" "$CANON_S2"
mv "$CANON_S1" "$CANON"
sleep 0.05
echo "cache-only rebuild" > "$CANON/out/test-out/extra.stamp"
l1 -C "$CANON" save --overlays >/dev/null
l1 -C "$CANON" push origin >/dev/null
mv "$CANON" "$CANON_S1"
mv "$CANON_S2" "$CANON"

out=$(l2 -C "$CANON" pull origin 2>&1); rc=$?
eq "Store 2 pull with unchanged source head and newer cache succeeds" 0 "$rc"
bytes3=$(python3 -c 'import re,sys; m=re.search(r"pull:.*?(\d+)\s+bytes", sys.stdin.read()); print(m.group(1) if m else -1)' <<<"$out")
echo "info: cache-only update pull wire bytes: $bytes3" >&2
ok "cache-only diff-pull downloads >0 and < 512 KiB (got $bytes3 bytes)" test "$bytes3" -gt 0 -a "$bytes3" -lt 524288
eq "cache-only new artifact materialized on single main line" "cache-only rebuild" "$(cat "$CANON/out/test-out/extra.stamp")"

# --- Fix 6a: `cache.local-limit` smaller than live head keeps live head intact and prints actionable warning ---
l2 -C "$CANON" config cache.local-limit 4M >/dev/null
gc_out=$(l2 -C "$CANON" gc 2>&1); gc_rc=$?
eq "gc with limit smaller than live head succeeds" 0 "$gc_rc"
has "gc emits actionable cache.local-limit warning" "layr config cache.local-limit <size>" "$gc_out"
eq "live head cache big.bin stays intact after gc" "$BIG2_SHA" "$(sha256_file "$CANON/out/test-out/big.bin")"

# --- Fix 6b: Cross-volume `line move` fails early with clear APFS/btrfs reflink diagnostic ---
for other in /dev/shm /tmp "$HOME"; do
    # A check sandbox refuses writes outside the work folder before the file system test.
    if [ -d "$other" ] && [ "$(dev_of "$other")" != "$(dev_of "$CANON")" ] && mkdir "$other/layr-xdev-probe.$$" 2>/dev/null; then
        rmdir "$other/layr-xdev-probe.$$"
        xv_out=$(l2 -C "$STORE2/projects/proj" line move main "$other/layr-xdev-test-$$" 2>&1); xv_rc=$?
        eq "cross-volume line move is refused" 1 "$xv_rc"
        has "cross-volume diagnostic names another file system" "another file system" "$xv_out"
        has "cross-volume diagnostic explains reflink / LAYR_ROOT" "LAYR_ROOT" "$xv_out"
        break
    fi
done

# Clean up moved lines outside $T? Both $CANON and $CANON_S1 are inside $T!
finish
