#!/bin/bash
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# Cache overlays (docs/cache-overlays.md): `regenerable` folders become folder overlays; a line has
# caches, so new lines from a line start warm; a merge brings caches back; a cache has no size
# limit; `overlay list` and `overlay repair` replace the removed `cache` commands. One user, so it
# runs on macOS and on Linux.
. "$(dirname "$0")/lib.sh"

sample $T/src
echo 'target regenerable cache-portable' > $T/src/.layrattributes
l init p --from $T/src -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
O=$LAYR_ROOT/projects/p/meta/overlays
cd $P/main
l protect main --remove >/dev/null 2>&1 || true
states() { ls "$O/$1/states" | wc -l | tr -d ' '; }

# 1. save --overlays makes the cache overlay of the folder and saves a state for the line. Its
#    readers are the machines the project trusts, not every user.
self_id=$(l remote self --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
l line new rel main >/dev/null
cd $P/rel
clear_cache_output target; mkdir -p target/debug; echo bin1 > target/debug/x
out=$(l save --overlays)
has "save --overlays names the cache overlay" "target: overlay $TG" "$out"
has "the overlay is a folder overlay with the cache properties" "folder=target history=last quiet merge=union-theirs" "$(l overlay list)"
row=$(l overlay list --size | grep $TG)
eq "overlay list shows the state of the folder" "cache" "$(echo "$row" | cut -f6)"
has "overlay list shows the size of the cache" "B" "$(echo "$row" | cut -f7)"
has "overlay list shows the saved overlay state" "saved " "$(echo "$row" | cut -f8)"
eq "status does not show the cache" "" "$(l status --short)"
readers=$(l overlay readers $TG)
has "this machine reads the cache overlay" "machine:$self_id" "$readers"
eq "not every user" "" "$(echo "$readers" | grep -x '\*')"
new_fs $T/m2 1G
other=$(env LAYR_ROOT=$T/m2/store $LAYR remote self --json)
other_id=$(echo "$other" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
other_key=$(echo "$other" | python3 -c 'import json,sys; print(json.load(sys.stdin)["public_key"])')
l remote add test-peer ssh://test/p >/dev/null
ok "trust another machine" l remote trust test-peer $other_id --public-key $other_key
l save --overlays -q
has "the next save --overlays adds it to the readers" "machine:$other_id" "$(l overlay readers $TG)"
no "overlay use refuses a folder overlay" l overlay use $TG
no "overlay move refuses a folder overlay" l overlay move $TG notes.txt

# 2. A new line from the line starts warm (dogfood item 10), and its cache is its own.
l line new warm rel >/dev/null
eq "a new line from the line has the cache" bin1 "$(cat $P/warm/target/debug/x)"
echo changed > $P/warm/target/debug/x
eq "the copy is separate" bin1 "$(cat target/debug/x)"
echo changed > $P/warm/target/debug/x

# 3. A new line from a named state of the line takes that line's cache (dogfood item 21).
echo more >> notes.txt
l save -a -m "a named state" -q
named=$(l rev-parse head)
l line new fromstate $named >/dev/null
eq "a new line from a named state of the line has the cache" bin1 "$(cat $P/fromstate/target/debug/x 2>/dev/null)"

# 4. history=last: each line keeps its newest cache state.
echo bin2 > target/debug/x
l save --overlays -q
echo bin3 > target/debug/x
l save --overlays -q
eq "the first state and the heads of rel, warm and fromstate stay" 3 "$(states $TG)"
l line new warm2 rel >/dev/null
eq "a new line takes the newest cache" bin3 "$(cat $P/warm2/target/debug/x)"

l line delete -D fromstate >/dev/null 2>&1
# A killed cache save leaves its copy in the overlay's work folder; a live one keeps its copy.
W=$O/$TG/meta/work
mkdir -p $W/01a1c1cc-17e2-7512-9e71-ceeaf1120e65.2000000000/debug $W/01a1c1cc-17e2-7512-9e71-ceeaf1120e66.$$
l gc --repair -q >/dev/null 2>&1
eq "gc drops the cache of a deleted line" 3 "$(states $TG)"
ok "gc removes the overlay work folder of a dead process" test ! -e $W/01a1c1cc-17e2-7512-9e71-ceeaf1120e65.2000000000
ok "gc keeps the overlay work folder of a live process" test -d $W/01a1c1cc-17e2-7512-9e71-ceeaf1120e66.$$

# 5. merge of a line takes its cache into the target (section 5).
cd $P/warm
echo w > target/debug/w
l save --overlays -q
cd $P/main
out=$(LAYR_TRACE=1 l merge warm 2>&1)
has "the merge brings the cache" "Took cache target" "$out"
# Check the merge interval itself: provenance preparation may open the overlay earlier too.
locks=$(printf '%s\n' "$out" | awk '
  /store lock taken: p$/ {p = 1; if (merging) bad = 1}
  /store lock held: p$/ {p = 0}
  /trace begin merge caches$/ {merging = 1; started = 1}
  merging && /store lock taken: p%'"$TG"'$/ {o = 1; if (p) bad = 1}
  / ms  merge caches$/ {merging = 0; ended = 1}
  END {if (started && ended && o && !bad) print "ok"}')
eq "the cache copy holds the overlay lock after the project lock is released" "ok" "$locks"
[ "$locks" = ok ] || printf '%s\n' "$out"
eq "main has the merged line's files" "changed w" "$(cat target/debug/x target/debug/w | tr '\n' ' ' | sed 's/ $//')"
eq "the incoming file wins" "changed" "$(cat target/debug/x)"
eq "status stays clean" "" "$(l status --short)"

# 6. A cache has no size limit (owner decision 2026-11-15): --gc was removed, and a limit that an older
# layr stored does nothing. A cache takes the space that it needs.
head -c 300000 /dev/zero > $P/rel/target/debug/big
head -c 150000 /dev/zero > $P/rel/target/debug/mid
touch -t 200001010000 $P/rel/target/debug/x
touch -t 200101010000 $P/rel/target/debug/mid
eq "overlay set --gc fails with exit 2" 2 "$(l overlay set $TG --gc lru:400K >/dev/null 2>&1; echo $?)"
has "the refusal says that a cache has no size limit" "a cache has no size limit" "$(l overlay set $TG --gc lru:400K 2>&1)"
l config overlay.$TG.gc lru:400K >/dev/null 2>&1
(cd $P/rel && l save --overlays -q >/dev/null 2>&1)
ok "a stored limit removes no old file" test -e $P/rel/target/debug/x
ok "nor the next oldest" test -e $P/rel/target/debug/mid
ok "the newest file stays" test -e $P/rel/target/debug/big
l gc >/dev/null 2>&1
ok "gc removes no file of the cache either" test -e $P/rel/target/debug/x
no "overlay list shows no gc setting" sh -c 'echo "$1" | grep -q "gc="' sh "$(l overlay list)"

# 7. A folder overlay made by hand.
ok "overlay create --folder" l overlay create deps --folder vendor/cache -q
has "it is a follow folder overlay" "folder=vendor/cache" "$(l overlay list)"
no "a second overlay for the same folder fails" l overlay create deps2 --folder vendor/cache
no "the shared mode is gone" l overlay create deps3 --folder x --mode shared
no "an absolute folder fails" l overlay create deps4 --folder /tmp

# 8b. The removed cache command is unknown; overlay repair makes a cache again.
no "cache list fails" l cache list
cd $P/rel
cp target/.layr-cache-location "$T/repair-location"
rm -rf target; mkdir -p target/debug
cp "$T/repair-location" target/.layr-cache-location
echo tool > target/debug/x
eq "overlay repair makes the plain folder a cache again" "target: a cache again" "$(l overlay repair $TG)"
eq "and keeps its files" "tool" "$(cat target/debug/x)"
ok "repair of a folder that is no cache path exits 0" l overlay repair deps
has "repair of a folder that is no cache path is a no-op with its reason" "not a cache path in this line" "$(l overlay repair deps 2>&1)"
cd $P/main

# 9. A protected line takes caches only with a merge that met its protection.
cd $P/main
l config check.unit 'test ! -e fail.txt'
l protect main --check unit --no-expect >/dev/null
l line new pm main >/dev/null
cd $P/pm
echo pm1 > target/debug/pm1
l save --overlays -q
cd $P/main
out=$(l merge pm 2>&1)
has "an up-to-date merge without a passing check carries no cache" "not merged" "$out"
no "so main has no file of it" test -e target/debug/pm1
cd $P/pm
echo code >> notes.txt
l save -a -m "pm code" -q
l save --overlays -q
cd $P/main
out=$(l merge pm 2>&1)
has "a merge whose check passed carries the cache" "Took cache target" "$out"
ok "main has the file" test -e target/debug/pm1
l protect main --check unit --approvals 1 --no-expect >/dev/null
cd $P/pm
echo pm2 > target/debug/pm2
l save --overlays -q
cd $P/main
out=$(l merge pm 2>&1)
has "a merge that lacks the approval carries no cache" "not merged" "$out"
no "so main has no new file" test -e target/debug/pm2
cd $P/pm
echo more >> notes.txt
l save -a -m "pm code 2" -q
l save --overlays -q
cd $P/main
# Root bypasses approvals (the Linux suite runs as root): the merge then succeeds, but it did not
# meet the protection, so it still carries no cache.
if [ "$(id -u)" = 0 ]; then
    has "a root merge without the approval carries no cache" "not merged" "$(l merge pm 2>&1)"
else
    no "a merge that lacks the approval is refused" l merge pm
fi
no "and carries no cache" test -e target/debug/pm2
l protect main --remove >/dev/null

# 8. A folder that .layrattributes no longer marks regenerable is not taken.
cd $P/main
ok "main has a cache to give" test -e target/debug/w
echo 'target -regenerable' > .layrattributes
l save -a -m "no cache" -q
l line new cold main >/dev/null
no "a new line does not take it" test -e $P/cold/target/debug/w

# 9. --folder saves one folder overlay; the other cache is left alone.
cd $P/main
printf 'target regenerable cache-portable\nsmall regenerable\n' > .layrattributes
echo 'small/' >> .gitignore
l save --overlays --folder small -q >/dev/null
mkdir -p small target/debug
echo s > small/f
echo t2 > target/debug/t2
out=$(l save --overlays --folder small)
has "--cache saves the named cache" "small: overlay $(overlay small)" "$out"
eq "--cache leaves the other cache" "" "$(echo "$out" | grep 'target: overlay')"
no "--cache with a path that is no cache fails" l save --overlays --folder nothing
no "--folder needs --overlays" l save --folder small

finish
