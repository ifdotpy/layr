#!/bin/bash
# ci:
# The byte limit of cache storage counts each extent once (docs/cache-overlays.md, "Byte limit of cache storage"): a
# cache state folder, the hot blobs cloned from it and a later state that keeps the same file share their blocks, so
# they are one copy, not three. Only a measured footprint drops caches: when compressed extents leave only an upper
# bound over the limit, gc says so and drops nothing. btrfs only (FIEMAP, compression by `chattr +c`).
. "$(dirname "$0")/lib.sh"
[ "$(uname -s)" = Linux ] && [ -z "${LAYR_OVERLAYFS_TEST_ROOT:-}" ] || { echo "$(basename "$0") (btrfs only): 0 passed, 0 failed"; exit 0; }
# As root the bulk btrfs scan measures compressed extents exactly.
[ "$(id -u)" != 0 ] || { echo "$(basename "$0") (not as root): 0 passed, 0 failed"; exit 0; }

sample "$T/src"
echo 'target regenerable cache-portable' > "$T/src/.layrattributes"
echo '/target' >> "$T/src/.gitignore"
l init p --from "$T/src" -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
O=$LAYR_ROOT/projects/p/meta/overlays/$TG
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
l migrate >/dev/null 2>&1
l overlay set "$TG" --history 10 >/dev/null
objects_of() { [ -e "$O/meta/objects/states/$1" ] && echo yes || echo no; }
head_of() { python3 -c 'import sqlite3,sys; r=sqlite3.connect(sys.argv[1]).execute("SELECT head FROM lines WHERE name=?", (sys.argv[2],)).fetchone(); print("" if r is None else r[0])' "$O/meta/db/layr.sqlite" "$1"; }

# Two caches that keep one 12 MB file: c1 has it, c2 adds a small file.
mkdir -p target
head -c 12000000 /dev/urandom > target/big.bin
echo c1 >> notes.txt; l save -qam c1
c1=$(head_of main)
echo 2 > target/n2.txt
echo c2 >> notes.txt; l save -qam c2
sync
named_kb() { du -sk --count-links "$O/meta/objects" "$O/states" 2>/dev/null | awk '{s += $1} END {print s}'; }
echo "info: every name counted: $(named_kb) KB" >&2

# 1. The limit is above one copy of the file and below the sum over names: nothing goes.
l config cache.local-limit 20M >/dev/null
out=$(l gc -n 2>&1)
case "$out" in *"would drop"* | *"may be crossed"*) FAIL=$((FAIL + 1)); echo "FAIL one copy fits the limit: $out" ;;
    *) PASS=$((PASS + 1)); echo "PASS one copy fits the limit" ;; esac
l gc -q >/dev/null 2>&1
eq "the older cache stays" yes "$(objects_of "$c1")"

# 2. A folder of the cache storage that gc may not read: the footprint is unknown, so nothing goes, and gc says why.
l config cache.local-limit 4M >/dev/null
hidden=$(find "$O/meta/objects/blobs" -mindepth 1 -maxdepth 1 -type d | head -1)
chmod 000 "$hidden"
out=$(l gc 2>&1)
chmod 755 "$hidden"
has "an unreadable folder leaves the footprint unknown" "may be crossed: no cache state dropped" "$out"
has "gc names the cause" "ermission denied" "$out"
eq "the older cache stays while the storage cannot be measured" yes "$(objects_of "$c1")"
has "doctor keeps why no cache went" "limit.unreadable" "$(l doctor --json)"

# 3. Below one copy, the older cache goes and the newest stays.
l config cache.local-limit 4M >/dev/null
out=$(l gc 2>&1)
has "a limit below one copy drops older caches" "over the limit 4.0 MiB (cache.local-limit): dropped" "$out"
eq "c1 went" no "$(objects_of "$c1")"
eq "the newest cache of main stays" yes "$(objects_of "$(head_of main)")"

# 4. Data without a disk location: compressed extents (FIEMAP gives their file length, not their disk length) and
# inline small files (each snapshot reports them again). Only located data can drop a cache: over the limit on the
# unlocated bound alone, nothing goes, and gc says why. A second project keeps project p's located bytes out.
sample "$T/src2"
echo 'target regenerable cache-portable' > "$T/src2/.layrattributes"
echo '/target' >> "$T/src2/.gitignore"
l init q --from "$T/src2" -q >/dev/null
Q=$LAYR_ROOT/projects/q/meta/overlays/$TG
cd "$LAYR_ROOT/projects/q/lines/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
l migrate >/dev/null 2>&1
l overlay set "$TG" --history 10 >/dev/null
mkdir -p target
if chattr +c target 2>/dev/null; then
    head -c 8000000 /dev/zero | tr '\0' a > target/text.txt
    echo c3 >> notes.txt; l save -qam c3
    c3=$(python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT head FROM lines WHERE name=?", ("main",)).fetchone()[0])' "$Q/meta/db/layr.sqlite")
    echo 4 > target/n4.txt
    echo c4 >> notes.txt; l save -qam c4
    sync
    l config cache.local-limit 2M >/dev/null
    out=$(l gc 2>&1)
    has "unlocated data over the limit drops nothing" "may be crossed: no cache state dropped on an estimate" "$out"
    has "gc names the unlocated bound" "without a disk location" "$out"
    eq "the older compressed cache stays" yes "$([ -e "$Q/meta/objects/states/$c3" ] && echo yes || echo no)"
    has "doctor keeps the upper estimate" "limit.upper-estimate" "$(l doctor --json)"
    # A copy of the project still needs room for the compressed file (its disk length is unknown, so its length).
    mkdir -p "$T/packed" && chattr +c "$T/packed" && cp --reflink=never target/text.txt "$T/packed/" && sync
    need=$("$LAYR" __project-space "$T/packed" | python3 -c 'import json,sys; print(json.load(sys.stdin)["need"])')
    ok "a project copy counts the compressed file ($need bytes)" test "$need" -ge 8000000
else
    echo "info: no chattr +c here: the compressed case is not run" >&2
fi

finish
