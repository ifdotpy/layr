#!/bin/bash
# ci: macos
# Two machines with one line at the same path share its caches through a store remote (the setup of t312): `layr pull`
# takes the newer cache of each folder alone, so a folder whose take fails leaves the others, which still report.
. "$(dirname "$0")/lib.sh"
[ "$(id -u)" != 0 ] || { echo "$(basename "$0") (not as root): 0 passed, 0 failed"; exit 0; }

S1=$T/store1
S2=$T/store2
CANON=$T/canon
mkdir -p "$T/remote" "$T/src"
l1() { LAYR_ROOT=$S1 "$LAYR" "$@"; }
l2() { LAYR_ROOT=$S2 LAYR_PAPER_KEY_FILE="$T/paper.txt" "$LAYR" "$@"; }
# The two lines take turns at the same path.
swap() { mv "$CANON" "$T/canon-$1" && mv "$T/canon-$2" "$CANON"; }
build() {
    for f in aa bb; do
        mkdir -p "$CANON/out/$f"
        echo "$1" > "$CANON/out/$f/result"
    done
    echo "$1" > "$CANON/input"
    l1 -C "$CANON" add input >/dev/null
    l1 -C "$CANON" save -m "build $1" >/dev/null
    l1 -C "$CANON" push origin >/dev/null
}
results() { echo "$(cat "$1/out/aa/result") $(cat "$1/out/bb/result")"; }

printf 'out/\n' > "$T/src/.gitignore"
printf 'out/aa regenerable cache-location-bound\nout/bb regenerable cache-location-bound\n' > "$T/src/.layrattributes"
echo 0 > "$T/src/input"
l1 init proj --from "$T/src" -q >/dev/null
l1 -C "$S1/projects/proj/lines/main" protect main --remove >/dev/null 2>&1 || true
l1 -C "$S1/projects/proj/lines/main" remote add origin "file://$T/remote" --paper-key-out "$T/paper.txt" >/dev/null
l1 -C "$S1/projects/proj" line move main "$CANON" >/dev/null
build 1
mv "$CANON" "$T/canon-s1"

l2 clone "file://$T/remote" proj >/dev/null
l2 -C "$S2/projects/proj/lines/main" protect main --remove >/dev/null 2>&1 || true
l2 -C "$S2/projects/proj" line move main "$CANON" >/dev/null
l2 -C "$CANON" pull origin >/dev/null 2>&1
eq "machine 2 took build 1" "1 1" "$(results "$CANON")"

swap s2 s1
sleep 0.05
build 2
swap s1 s2

# A pull whose take of out/aa fails still takes out/bb, reports it, and exits 0.
out=$(LAYR_TEST_CACHE_TAKE_FAIL=out/aa l2 -C "$CANON" pull origin --json 2>"$T/pull.err"); rc=$?
eq "the pull succeeds" 0 "$rc"
eq "out/bb took build 2, out/aa kept build 1" "1 2" "$(results "$CANON")"
has "the failed folder is a warning" "out/aa" "$(cat "$T/pull.err")"
ok "the pull reports the folder that took a cache" python3 -I -c '
import json, sys
caches = json.loads(sys.argv[1].strip().splitlines()[-1])["caches"]
assert [c["folder"] for c in caches] == ["out/bb"], caches
' "$out"
finish
