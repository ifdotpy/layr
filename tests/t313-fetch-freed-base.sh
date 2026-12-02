#!/bin/bash
# ci: macos
# `fetch --heads` restores the final state of a deleted line (an undo of the delete needs it). A freed parent of
# that state is no base for the restore, even while the local object store still holds its objects: no read builds a
# freed state (src/repo.rs, `check_state`). On 2026-12-01 a free under low disk left such a parent in two projects,
# and every fetch stopped with "state <id> was freed".
. "$(dirname "$0")/lib.sh"
[ "$(id -u)" != 0 ] || { echo "$(basename "$0") (not as root): 0 passed, 0 failed"; exit 0; }

sample "$T/src"
l init p --from "$T/src" -q >/dev/null
P=$LAYR_ROOT/projects/p
DB=$P/meta/db/layr.sqlite
q() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); print(c.execute(sys.argv[2]).fetchone()[0])' "$DB" "$1"; }
exec_sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute(sys.argv[2]); c.commit()' "$DB" "$1"; }
cd "$P/lines/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
l remote add cloud "file://$T/archive" --paper-key-out "$T/paper.txt" >/dev/null 2>&1

l line new -q gone >/dev/null
cd "$P/lines/gone" || exit 1
echo one > g.txt; l add g.txt >/dev/null; l save -qm one
parent=$(q "select id from states where display='$(l rev-parse head)'")
echo two > g.txt; l save -a -qm two
final=$(q "select id from states where display='$(l rev-parse head)'")
cd "$P/lines/main" || exit 1
l push cloud -q >/dev/null 2>&1
l line delete -D --discard gone >/dev/null
l push cloud -q >/dev/null 2>&1

# The local object store takes the parent, as on a store that keeps its states as objects.
ok "the object store takes the states" l migrate
eq "the object store holds the parent" yes "$(test "$(q "select json_extract(rec, '\$.tree') is not null from states where id='$parent'")" = 1 && echo yes)"
# Both states freed, as a free does: no storage, the records stay.
exec_sql "update states set present=0, deleted=1 where id in ('$parent', '$final')"
# The final state's objects are gone here too: only the remote can give it, from a base.
exec_sql "update states set rec=json_remove(rec, '\$.tree', '\$.times') where id='$final'"
for d in "$P/states/$parent" "$P/states/$final" "$P/deltas/$parent" "$P/deltas/$final"; do
    chflags -R nouchg,noschg "$d" 2>/dev/null; /bin/chmod -R -N "$d" 2>/dev/null; chattr -R -i "$d" 2>/dev/null; chmod -R u+w "$d"
    rm -rf "$d"
done
no "the parent has no storage" test -e "$P/states/$parent" -o -e "$P/deltas/$parent"
no "the final state has no storage" test -e "$P/states/$final" -o -e "$P/deltas/$final"
out=$(l fetch cloud --heads --overlay main 2>&1); code=$?
eq "fetch --heads succeeds with a freed parent" 0 "$code"
no "and does not read the freed parent" grep -q "was freed" <<<"$out"
eq "it restores the final state of the deleted line" 1 "$(q "select present from states where id='$final'")"
eq "the parent stays freed" 1 "$(q "select deleted from states where id='$parent'")"
finish
