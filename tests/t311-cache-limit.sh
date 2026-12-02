#!/bin/bash
# ci: macos
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# Byte limit of cache storage (docs/cache-overlays.md, "Byte limit of cache storage"): when the object store and the
# state folders of the cache overlays of a project take more than `cache.local-limit` here, `layr gc` drops the local
# copy of the caches that were used last longest ago until they fit. Their records stay. The newest cache of each line
# with a working folder stays, and so does a cache that a running command pinned. Packs lose the objects of the caches
# that went.
. "$(dirname "$0")/lib.sh"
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

db() { python3 -c 'import sqlite3,sys; r=sqlite3.connect(sys.argv[1]).execute(sys.argv[2], sys.argv[3:]).fetchone(); print("" if r is None else r[0])' "$O/meta/db/layr.sqlite" "$@"; }
head_of() { db "SELECT head FROM lines WHERE name=?" "$1"; }
objects_of() { [ -e "$O/meta/objects/states/$1" ] && echo yes || echo no; }
# Allocated bytes of the object store and the state folders, every name counted (an upper bound of what layr counts).
kb() { python3 - "$O" <<'EOF'
import os, sys
total = 0
for part in ("meta/objects", "states", "deltas"):
    for root, dirs, files in os.walk(os.path.join(sys.argv[1], part)):
        for name in dirs + files:
            try:
                total += os.lstat(os.path.join(root, name)).st_blocks * 512
            except FileNotFoundError:
                pass
print(total // 1024)
EOF
}
packs_kb() { du -sk "$O/meta/objects/packs" | cut -f1; }

# Four caches with a large file of their own (10 MB each), then five small builds: the four leave the hot window
# (`objects.hot-states`, 5), so gc packs their files (cold).
mkdir -p target
for c in 1 2 3 4; do
    head -c 10000000 /dev/urandom > "target/big$c.bin"
    shasum < "target/big$c.bin" > "$T/big$c.sum"
    echo "c$c" >> notes.txt; l save -qam "c$c"
    eval "s$c=\$(l rev-parse head)"
    eval "c$c=\$(head_of main)"
    rm "target/big$c.bin"
done
for n in 5 6 7 8 9; do
    echo "$n" > "target/n$n.txt"
    echo "c$n" >> notes.txt; l save -qam "c$n"
done
l gc -q >/dev/null 2>&1
ok "the large files of the old caches are in packs" test "$(packs_kb)" -gt 35000
start=$(kb)
echo "info: cache storage before: $start KB, packs $(packs_kb) KB" >&2

# The cache c1 is used again (a new line takes it), so c2 is the cache used longest ago. A command pins c3.
l line new u "$s1" >/dev/null 2>&1
eq "the new line takes the old cache" "$(cat "$T/big1.sum")" "$(shasum < "$P/u/target/big1.bin")"
l line delete u -f >/dev/null 2>&1
sleep 300 &
holder=$!
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("INSERT INTO owners(state, kind, holder) VALUES(?, ?, ?)", (sys.argv[2], "pin", sys.argv[3] + ":")); c.commit()' \
    "$O/meta/db/layr.sqlite" "$c3" "$holder"

no "a limit that is no size is refused" l config cache.local-limit lots
l config cache.local-limit 32M >/dev/null
out=$(l gc -n 2>&1)
has "gc -n names what it would drop" "over the limit 32.0 MiB (cache.local-limit): would drop" "$out"
eq "gc -n drops nothing" yes "$(objects_of "$c2")"
out=$(l gc 2>&1); code=$?
eq "gc works" 0 "$code"
has "gc drops the caches used longest ago" "cache state(s) used longest ago (their own files" "$out"
has "gc measures the storage again" ", now " "$out"
eq "the objects of c2 went" no "$(objects_of "$c2")"
eq "c2 has no folder here" "" "$(ls -d "$O/states/$c2" 2>/dev/null)"
eq "the record of c2 stays" 0 "$(db "SELECT deleted FROM states WHERE id=?" "$c2")"
eq "c1, used again, stays" yes "$(objects_of "$c1")"
eq "c3, pinned, stays" yes "$(objects_of "$c3")"
eq "c4 stays" yes "$(objects_of "$c4")"
after=$(kb)
echo "info: cache storage after: $after KB, packs $(packs_kb) KB" >&2
ok "the cache storage fits the limit ($start KB to $after KB)" test "$after" -le $((32 * 1024))
ok "the packs lost the file of c2" test "$(packs_kb)" -lt 32000
out=$(l gc 2>&1)
no "a second gc drops nothing" grep -q "dropped" <<<"$out"

# A new line from the state of the dropped cache starts cold; one from a kept cache gets it.
out=$(l line new from2 "$s2" 2>&1); code=$?
eq "a new line from the state of a dropped cache works" 0 "$code"
no "it starts cold" test -e "$P/from2/target/big2.bin"
l line new from3 "$s3" >/dev/null 2>&1
eq "a new line from a kept cold cache gets it" "$(cat "$T/big3.sum")" "$(shasum < "$P/from3/target/big3.bin" 2>/dev/null)"
l line delete from2 from3 -f >/dev/null 2>&1

# Without the pin, a lower limit drops c3 and c1 too, also as the final caches of the deleted lines u and from3. The newest cache of main, whose working folder is here, stays.
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null
l config cache.local-limit 5M >/dev/null
out=$(l gc 2>&1)
has "a lower limit drops more" "dropped" "$out"
eq "c3 went" no "$(objects_of "$c3")"
eq "c1 went" no "$(objects_of "$c1")"
eq "the newest cache of main stays" yes "$(objects_of "$(head_of main)")"
eq "the cache folder of main keeps its files" 9 "$(cat target/n9.txt)"
ok "the packs hold almost nothing now ($(packs_kb) KB)" test "$(packs_kb)" -lt 12000

# `off`: no limit.
l config cache.local-limit off >/dev/null
out=$(l gc 2>&1)
no "with the limit off, gc drops nothing" grep -q "dropped" <<<"$out"
ok "fsck accepts the dropped caches" l fsck

finish
