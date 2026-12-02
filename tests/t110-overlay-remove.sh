#!/bin/bash
# ci: macos overlayfs
# Cache overlays and their removal (docs/cache-overlays.md, sections 3 and 7). A cache overlay
# applies only in lines where its folder is a cache path: `overlay list` and `overlay repair` agree
# there and saves ignore it. `overlay remove` drops a cache overlay from the project; a versioned
# overlay is refused. One user, so it runs on macOS and on Linux.
. "$(dirname "$0")/lib.sh"

cache=pkg/.layr-retest
sample $T/src
printf '%s/\n' "$cache" >> $T/src/.gitignore
l init p --from $T/src -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
O=$LAYR_ROOT/projects/p/meta/overlays
cd $P/main
l protect main --remove >/dev/null 2>&1 || true
# The name and the state of the folder overlay of line a (the overlay name is a hash here).
name_of() { l overlay list | grep -F "folder=$cache" | cut -f1 | sed 's/^[* ]*//'; }
state_of() { l overlay list | grep -F "folder=$cache" | cut -f6; }

# 1. Line a marks the folder regenerable and saves its cache: the overlay follows line a.
l line new a main >/dev/null
cd $P/a
printf '%s regenerable\n' "$cache" > .layrattributes
# Establish this location before the build writes output.
l save --overlays -q >/dev/null || exit 1
mkdir -p "$cache" && echo cached > "$cache/out.bin"
out=$(l save --overlays)
has "save --overlays names the folder overlay" "$cache: overlay" "$out"
name=$(name_of)
eq "line a has the cache" "cache" "$(state_of)"

# 2. Line main does not mark the folder: list and repair agree, with no repair hint.
cd $P/main
out=$(l overlay list)
has "main: overlay list says the folder is no cache path" "not a cache path in this line" "$out"
eq "main: overlay list gives no repair hint" "0" "$(echo "$out" | grep -c 'overlay repair')"
out=$(l overlay repair "$name")
rc=$?
eq "main: overlay repair exits 0" "0" "$rc"
has "main: overlay repair says the folder is no cache path" "not a cache path in this line" "$out"
eq "main: status is clean" "" "$(l status --short)"
echo more >> notes.txt
ok "main: a named save works" l save -a -m "main change" -q
ok "main: save --overlays works" l save --overlays -q
eq "main: the cache overlay of line a is still there for line a" "cache" "$(cd $P/a && state_of)"

# 3. A versioned overlay is refused by remove, with a reason.
l overlay create keys -q >/dev/null
no "overlay remove refuses a versioned overlay" l overlay remove keys
out=$(l overlay remove keys 2>&1)
has "the refusal says the overlay holds history" "has no platform: remove takes only an overlay of build output" "$out"

# 4. Remove the cache overlay: the folder stays in line a as a plain folder with its files.
# The same cache path in main has a symlink ancestor and no saved cache.
elsewhere=$T/elsewhere/${cache##*/}
mkdir -p "$elsewhere" && echo outside > "$elsewhere/out.bin" && ln -s "$T/elsewhere" pkg || exit 1
(cd "$P/a" && l add .layrattributes && l save -qm 'declare cache' && l line new -q warm a) || exit 1
eq "a new line starts with the saved cache" cached "$(cat "$P/warm/$cache/out.bin")"
echo warm > "$P/warm/$cache/out.bin" || exit 1
if [ "$(uname -s)" = Linux ]; then
    exec {writer}>>"$P/warm/$cache/out.bin" || exit 1
    out=$(l overlay remove "$name" 2>&1); rc=$?
    exec {writer}>&-
    no "a cache with an open writer refuses removal" test "$rc" = 0
    has "the refusal names the busy cache" "in use by" "$out"
    eq "the overlay remains available for retry" "$name" "$(cd "$P/a" && name_of)"
fi
if [ -n "${LAYR_OVERLAYFS_TEST_ROOT:-}" ]; then
    objects=$LAYR_ROOT/.layr-overlayfs/objects
    ls -1 "$objects" | LC_ALL=C sort > "$T/objects-before"
    exec {reader}<"$P/warm/$cache/out.bin" || exit 1
    out=$(l overlay remove "$name" 2>&1); rc=$?
    no "an open reader prevents conversion of the mount" test "$rc" = 0
    has "the refusal names the open cache" "close files in the cache" "$out"
    ls -1 "$objects" | LC_ALL=C sort > "$T/objects-after"
    eq "the refused conversion leaves no new private object" "" "$(LC_ALL=C comm -13 "$T/objects-before" "$T/objects-after")"
    eq "the store opens while the reader remains" "$name" "$(cd "$P/a" && name_of)"
    ok "the taken cache remains writable" touch "$P/warm/$cache/out.bin"
    exec {reader}<&-
fi
states_before=$(ls "$O/$name/states" | wc -l | tr -d ' ')
ok "overlay remove removes the cache overlay" l overlay remove "$name"
eq "a line with a symlink ancestor keeps its external file" outside "$(cat "$cache/out.bin")"
rm pkg || exit 1
eq "the folder of line a keeps its files" "cached" "$(cat "$P/a/$cache/out.bin")"
eq "the taken cache keeps its own output" warm "$(cat "$P/warm/$cache/out.bin")"
ok "the taken cache became a removable directory" rm -r "$P/warm/$cache"
eq "no line shows the overlay (line a)" "0" "$(cd $P/a && l overlay list | grep -Fc "folder=$cache")"
eq "no line shows the overlay (main)" "0" "$(l overlay list | grep -Fc "folder=$cache")"
eq "remove names no overlay of the folder any more" "" "$(cd $P/a && name_of)"

# 5. A new line does not get the overlay.
l line new fresh main >/dev/null
eq "a new line has no cache folder" "" "$(ls "$P/fresh/$cache" 2>/dev/null)"

# 6. The states of the removed overlay are freed by a plain gc (a user's gc and fsck saw nothing to free and
# 2.6 GB stayed, 2026-11-15); only its empty first state stays, and fsck finds no leftover.
ok "the overlay had states to free" test "$states_before" -gt 1
out=$(l gc 2>&1); rc=$?
eq "gc reports the states that the removed overlay left (exit 1)" "1" "$rc"
has "gc names the removed overlay and what --repair frees" "removed overlay $name: " "$out"
has "the report points at gc --repair" "would be freed by \`layr gc --repair\`" "$out"
l gc --repair -q >/dev/null
eq "gc frees the states of the removed overlay" "1" "$(ls "$O/$name/states" | wc -l | tr -d ' ')"
no "gc reports nothing of the overlay after the repair" grep -q "removed overlay" <<<"$(l gc 2>&1)"

# 7. A new save --overlays of the folder makes a cache overlay again.
cd $P/a
out=$(l save --overlays)
has "save --overlays makes the overlay again" "$cache: overlay" "$out"
eq "line a shows the new cache" "cache" "$(state_of)"
# The key manager who removed it made it again: the authority of the name moves to the new overlay. Before, every
# read of the overlay authority failed with "conflicting overlay creator", also the fetch of every other machine
# (2026-11-29).
out=$(l overlay managers "$name" 2>&1); code=$?
eq "the new overlay has its key manager" 0 "$code"
no "and no creator conflict" grep -q "conflicting overlay creator" <<<"$out"

finish
