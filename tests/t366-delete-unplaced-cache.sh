#!/bin/bash
# ci: macos overlayfs
# `line delete` of a line whose cache folder holds output without its location provenance (a folder that an older
# layr made has no marker). Every save refuses such a folder, and the final save of the delete failed with
# "incompatible or missing location provenance" until a person removed the folder. The delete now puts the folder
# into the trash with a warning, and the line goes. A save keeps refusing it. A line whose marked cache folder held
# output could not be deleted at all ("moved during the command (head X -> X)").
. "$(dirname "$0")/lib.sh"
trap cleanup EXIT
mkdir -p "$T/src/web"
(cd "$T/src" && git init -q && echo '{"name":"w"}' > web/package.json &&
    printf 'web/node_modules regenerable\n' > .layrattributes && printf 'web/node_modules\n' > .gitignore &&
    git add -A && git -c user.name=t -c user.email=t@t commit -qm init)
ok 'init' l init p --from "$T/src" -q
M=$LAYR_ROOT/projects/p/lines/main
ok 'a line' bash -c "cd '$M' && '$LAYR' line new -q old"
W=$LAYR_ROOT/projects/p/lines/old
ok 'a new line marks its cache folder' test -f "$W/web/node_modules/.layr-cache-location"
# What an older layr left: output and no marker.
rm -f "$W/web/node_modules/.layr-cache-location"
mkdir -p "$W/web/node_modules/x" && echo 1 > "$W/web/node_modules/x/index.js"
OUT=$(cd "$W" && "$LAYR" save -m x 2>&1)
has 'a save still refuses the folder' 'location provenance' "$OUT"
OUT=$(cd "$M" && "$LAYR" line delete old 2>&1)
RC=$?
eq 'line delete succeeds' 0 "$RC"
has 'it names the folder that goes' 'cache web/node_modules holds output' "$OUT"
no 'the folder of the line is gone' test -e "$W"
no 'the line is gone' bash -c "cd '$M' && '$LAYR' line list | grep -qw old"

# A cache folder with its marker and output: the final save does not see the receipt `.layr-times` that preparation
# writes into it as a change of the working folder. Before, every final save was stale ("moved during the command").
ok 'a second line' bash -c "cd '$M' && '$LAYR' line new -q kept"
K=$LAYR_ROOT/projects/p/lines/kept
mkdir -p "$K/web/node_modules/y" && echo 2 > "$K/web/node_modules/y/index.js"
OUT=$(cd "$M" && "$LAYR" line delete kept 2>&1)
eq 'a line with marked cache output deletes' "Deleted line kept" "$(echo "$OUT" | cut -d' ' -f1-3)"
no 'no warning for a marked folder' grep -q 'holds output' <<<"$OUT"

ok 'a third line' bash -c "cd '$M' && '$LAYR' line new -q saved"
S=$LAYR_ROOT/projects/p/lines/saved
mkdir -p "$S/web/node_modules/z" && echo 3 > "$S/web/node_modules/z/index.js"
echo '{"name":"w2"}' > "$S/web/package.json"
ok 'a save of a line with cache output' bash -c "cd '$S' && '$LAYR' add web/package.json && '$LAYR' save -qm change"
ok 'the saved line deletes' bash -c "cd '$M' && '$LAYR' line delete -D saved"
finish
