#!/bin/bash
# ci: macos
# `gc.evict on`: `gc --repair` drops the local trees of saved states that a store remote holds (docs/ownership.md,
# "States that a store remote holds"), and a read takes a tree back from the store. Three faults kept every tree:
# a keyless store never got the read mark of this machine; a copy counted only under the remote name of the push
# (a remote that the person named again kept all of them); and on APFS each saved state is the base of a thin layer
# that stays, so its tree stayed.
. "$(dirname "$0")/lib.sh"
trap cleanup EXIT
sample "$T/src"
ok 'init' l init p --from "$T/src" -q
M=$LAYR_ROOT/projects/p/lines/main
ok 'a line' bash -c "cd '$M' && '$LAYR' line new -q topic"
W=$LAYR_ROOT/projects/p/lines/topic
DB=$LAYR_ROOT/projects/p/meta/db/layr.sqlite
for i in $(seq 1 25); do (cd "$W" && echo "$i" > evict.txt && "$LAYR" add evict.txt && "$LAYR" save -qm "s$i") || exit 1; done
FIRST=$(sqlite3 "$DB" "select id from states where json_extract(rec,'$.message')='s1'")
ok 'a store remote' bash -c "cd '$W' && '$LAYR' remote add cloud 'file://$T/remote-store'"
ok 'push' bash -c "cd '$W' && '$LAYR' push cloud --line topic -q"
ok 'the push marks the keyless store as read' bash -c "ls '$LAYR_ROOT'/projects/p/meta/remote-stores/*/read"
# The person names the same store again.
ok 'remove the remote' bash -c "cd '$W' && '$LAYR' remote remove cloud"
ok 'the same store under another name' bash -c "cd '$W' && '$LAYR' remote add store 'file://$T/remote-store'"
ok 'gc.evict on' bash -c "cd '$W' && '$LAYR' config gc.evict on"
present() { sqlite3 "$DB" "select count(*) from states where present=1 and json_extract(rec,'$.message') like 's%'"; }
BEFORE=$(present)
OUT=$(cd "$W" && "$LAYR" gc --repair 2>&1)
has 'gc reports the eviction' 'that a store remote holds' "$OUT"
AFTER=$(present)
ok "gc evicted saved states ($BEFORE to $AFTER present)" test "$AFTER" -lt "$BEFORE"
eq 'the first save has no local tree' 0 "$(sqlite3 "$DB" "select present from states where id='$FIRST'")"
no 'its folder is gone' test -e "$LAYR_ROOT/projects/p/states/$FIRST"
eq 'a read takes the evicted tree back from the store' 1 "$(cd "$W" && "$LAYR" show "$(sqlite3 "$DB" "select display from states where id='$FIRST'"):./evict.txt")"
eq 'the head stays' 25 "$(cat "$W/evict.txt")"
finish
