#!/bin/bash
# ci: macos
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# A push sends a cache state that is here only as objects from the object store (docs/cache-overlays.md, "One copy
# on disk"): it reads the files of the tree and builds no state folder. A cold state (packs, deltas, chunks) took a
# full copy on disk before: 28 GiB for a push of three states of target.macos-aarch64 (2026-11-29). A key change
# carries such a kept state into the new epoch the same way.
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
l remote add cloud "file://$T/archive" --paper-key-out "$T/paper.txt" >/dev/null 2>&1
l overlay set "$TG" --history 10 >/dev/null
r1=machine:$(python3 -c 'import uuid; print(uuid.uuid4())')
r2=machine:$(python3 -c 'import uuid; print(uuid.uuid4())')
l overlay readers "$TG" "$r1" "$r2" >/dev/null 2>&1

head_of() { python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT head FROM lines WHERE name=?", (sys.argv[2],)).fetchone()[0])' "$O/meta/db/layr.sqlite" "$1"; }
present() { python3 -c 'import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute("SELECT present FROM states WHERE id=?", (sys.argv[2],)).fetchone()[0])' "$O/meta/db/layr.sqlite" "$1"; }
folders() { find "$O/states" -mindepth 1 -maxdepth 1 -name "$1*" 2>/dev/null | wc -l | tr -d ' '; }
staged() { find "$O" -name '.layr-apfs*' -o -name '.layr-fs-*' -o -name '.layr-write-*' 2>/dev/null | grep -v '/object-reads$' | head -3; }

# The cache c1 holds big.bin (24 MB). Six later caches of the line leave it out of the hot window
# (`objects.hot-states`, 5): gc packs its blobs (cold) and retires the state folders.
mkdir -p target/debug
head -c 24000000 /dev/urandom > target/debug/big.bin
printf 'link target\n' > target/debug/small.txt
ln -s small.txt target/debug/link
chmod 755 target/debug/small.txt
echo c1 >> notes.txt; l save -qam c1
s1=$(l rev-parse head)
c1=$(head_of main)
big=$(shasum < target/debug/big.bin)
rm target/debug/big.bin
for n in 2 3 4 5 6 7; do
    echo "$n" > "target/debug/n$n.txt"
    echo "c$n" >> notes.txt; l save -qam "c$n"
done
s7=$(l rev-parse head)
l gc -q >/dev/null 2>&1
eq "gc retires the folder of the old cache state" 0 "$(folders "$c1")"
eq "the old cache state has no folder here" 0 "$(present "$c1")"
ok "its large file is cold: no hot blob holds it" test -z "$(find "$O/meta/objects/blobs" -type f -size +20000k 2>/dev/null)"

# The push reads the tree of c1 from the objects: no state folder, no staging folder, and no file read back.
out=$(LAYR_TRACE=1 l push cloud 2>&1); code=$?
eq "the push works" 0 "$code"
no "the push builds no tree of a cache state from the objects" grep -q " from objects" <<<"$out"
eq "no folder of the cold cache state stays" 0 "$(folders "$c1")"
eq "and records no tree of it here" 0 "$(present "$c1")"
eq "no staging folder stays" "" "$(staged)"
eq "no object read stays" "" "$(find "$O/meta/object-reads" -type f 2>/dev/null | head -3)"
ok "the remote has the cache state" test -n "$(find "$T/archive/overlays" -path "*/states/$c1/*.tree.age" 2>/dev/null)"

# Another machine reads the cache back with its bytes, its link and its mode.
bl() { env LAYR_ROOT="$T/b/store" "$LAYR" "$@"; }
read bid bkey <<<"$(bl remote self --json | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d["id"], d["public_key"])')"
l remote trust cloud "$bid" --public-key "$bkey" >/dev/null
l overlay readers "$TG" "$r1" "$r2" "machine:$bid" >/dev/null 2>&1
l push cloud -q >/dev/null 2>&1
bl clone "file://$T/archive" p -q >/dev/null 2>&1
B=$T/b/store/projects/p/lines
(cd "$B/main" && bl line new from1 "$s1" >/dev/null 2>&1)
eq "the other machine gets the large file of the cold state" "$big" "$(shasum < "$B/from1/target/debug/big.bin" 2>/dev/null)"
eq "and its link" small.txt "$(readlink "$B/from1/target/debug/link" 2>/dev/null)"
ok "and the mode of its files" test -x "$B/from1/target/debug/small.txt"
# The later states went up as changes on the state before (two object trees compare by their folder ids).
(cd "$B/main" && bl line new from7 "$s7" >/dev/null 2>&1)
eq "the newest cache comes with the file of its last build" 7 "$(cat "$B/from7/target/debug/n7.txt" 2>/dev/null)"
eq "and the files of the builds before" 2 "$(cat "$B/from7/target/debug/n2.txt" 2>/dev/null)"
no "and without the file that a later build removed" test -e "$B/from7/target/debug/big.bin"

# A key change (a reader leaves) starts a new epoch with the kept caches that are here, also those here only as
# objects. It builds no folder of them either.
l overlay readers "$TG" "$r2" "machine:$bid" >/dev/null 2>&1
out=$(LAYR_TRACE=1 l push cloud 2>&1); code=$?
eq "the push of the key change works" 0 "$code"
no "the key change builds no tree of a cache state from the objects" grep -q " from objects" <<<"$out"
no "it leaves out no cache state that is here as objects" grep -q "are not on this machine" <<<"$out"
has "it deletes the old epoch" "of older key epochs" "$out"
eq "the key change builds no folder of the cold cache state" 0 "$(folders "$c1")"
eq "no staging folder stays after the key change" "" "$(staged)"
rm -rf "$B/from1"
(cd "$B/main" && bl fetch origin -q >/dev/null 2>&1; bl line delete from1 -f >/dev/null 2>&1; bl line new again1 "$s1" >/dev/null 2>&1)
eq "the other machine gets the cold state from the new epoch" "$big" "$(shasum < "$B/again1/target/debug/big.bin" 2>/dev/null)"

finish
