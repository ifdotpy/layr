#!/bin/bash
# macOS: `layr line convert <line> --fast` makes a classic line a fast line at the same folder and
# with the same id. Its cache keeps its files (a rename), an ignored file stays, and the line has
# no changes. A line with unsaved changes is refused. A fast line whose cache link a command read
# is deleted at the first try (the delete once failed with "No such file or directory").
# Needs the LayrFS extension; LAYR and an isolated LAYR_ROOT. Run as the user who owns the lines.
set -u
[ "$(uname -s)" = Darwin ] || { echo 'PASS: macOS only'; exit 0; }
: "${LAYR:?}" "${LAYR_ROOT:?}"
export LAYR_AUTHOR_NAME=Convert LAYR_AUTHOR_EMAIL=convert@example.invalid GIT_CONFIG_GLOBAL=/dev/null
L=$LAYR
fails=0
check() { # check <description> <expected> <actual>
  if [ "$2" = "$3" ]; then echo "ok: $1"; else echo "FAIL: $1"; echo "  expected: $2"; echo "  actual:   $3"; fails=$((fails + 1)); fi
}
work=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/layr-fast-convert.XXXXXX")" && pwd -P)
p=fastconvert-$(date +%s)-$$
src=$work/s; mkdir -p "$src"
printf 'target regenerable\n' > "$src/.layrattributes"
printf 'target/\n.local\n' > "$src/.gitignore"
printf 'one\n' > "$src/f1"
$L init $p --from "$src" -q >/dev/null
M=$LAYR_ROOT/projects/$p/lines/main
cd "$M" && $L protect main --remove >/dev/null
$L migrate --delete-old >/dev/null
$L line new c --classic -q || { echo 'FAIL: line new --classic'; exit 1; }
C=$LAYR_ROOT/projects/$p/lines/c
id_before=$($L line list --json 2>/dev/null | perl -0ne 'print $1 if /"id":\s*"([^"]+)"[^}]*"name":\s*"c"/')
mkdir -p "$C/target/debug"; printf 'built\n' > "$C/target/debug/out"
printf 'local\n' > "$C/.local"
printf 'new\n' > "$C/u1"
check "convert refuses unsaved changes" "1" "$($L line convert c --fast >/dev/null 2>&1; echo $?)"
check "the refused line stays classic" "no" "$(mount | grep -q " on $C " && echo yes || echo no)"
rm "$C/u1"
check "convert refuses in the line's folder" "1" "$(cd "$C" && $L line convert c --fast >/dev/null 2>&1; echo $?)"
check "convert" "0" "$($L line convert c --fast >/dev/null 2>&1; echo $?)"
check "the folder is a LayrFS mount" "yes" "$(mount | grep " on $C " | grep -q layrfs && echo yes || echo no)"
check "a file of the state" "one" "$(cat "$C/f1" 2>&1)"
check "the cache is a link" "yes" "$([ -L "$C/target" ] && echo yes || echo no)"
check "the cache keeps its files" "built" "$(cat "$C/target/debug/out" 2>&1)"
check "the ignored file stays" "local" "$(cat "$C/.local" 2>&1)"
check "the line has no changes" "" "$(cd "$C" && $L status --porcelain 2>&1)"
id_after=$($L line list --json 2>/dev/null | perl -0ne 'print $1 if /"id":\s*"([^"]+)"[^}]*"name":\s*"c"/')
check "the line keeps its id" "$id_before" "$id_after"
check "no classic folder stays" "" "$(ls -A "$LAYR_ROOT/projects/$p/lines" | grep classic)"
# A write and a removal after the check for unsaved changes stay changes of the fast line.
$L line new e --classic -q || { echo 'FAIL: line new e'; exit 1; }
E=$LAYR_ROOT/projects/$p/lines/e
LAYR_TEST_CONVERT_PAUSE_MS=3000 $L line convert e --fast >/dev/null 2>&1 &
cv=$!
sleep 1.5
printf 'late\n' > "$E/f1"; rm "$E/.gitignore"
wait $cv
check "convert during a write" "0" "$?"
check "the late write is in the fast line" "late" "$(cat "$E/f1" 2>&1)"
check "the late write and removal are changes" " D .gitignore
 M f1" "$(cd "$E" && $L status --porcelain 2>&1 | sort)"
$L line delete -D --discard e >/dev/null 2>&1
# A .git folder that the user made holds local commits: no conversion.
$L line new g --classic -q || { echo 'FAIL: line new g'; exit 1; }
G=$LAYR_ROOT/projects/$p/lines/g
git -C "$G" init -q 2>/dev/null
check "convert refuses a .git folder of the user" "1" "$($L line convert g --fast >/dev/null 2>&1; echo $?)"
check "the refused line keeps its .git folder" "yes" "$([ -d "$G/.git" ] && echo yes || echo no)"
rm -rf "$G/.git"; $L line delete -D --discard g >/dev/null 2>&1
check "a fast line is not converted again" "1" "$($L line convert c --fast >/dev/null 2>&1; echo $?)"
printf 'two\n' > "$C/f2"
ln "$C/f2" "$C/f2-hard"
check "hard link created in fast line" "yes" "$([ "$(stat -f '%i' "$C/f2")" = "$(stat -f '%i' "$C/f2-hard")" ] && echo yes || echo no)"
check "a save with hard link in the fast line" "0" "$(cd "$C" && $L add f2 f2-hard >/dev/null 2>&1 && $L save -qm two >/dev/null 2>&1; echo $?)"
# A stacked line (showing a patch overlay) converts to a fast line cleanly and preserves overlay files.
$L overlay create patchov >/dev/null || { echo 'FAIL: overlay create patchov'; exit 1; }
$L line new ov --classic -q || { echo 'FAIL: line new ov'; exit 1; }
OV=$LAYR_ROOT/projects/$p/lines/ov
(cd "$OV" && $L overlay use patchov >/dev/null && printf 'overlay-file\n' > ov.txt && $L add ov.txt >/dev/null && $L save -qm ov >/dev/null) || { echo 'FAIL: setup stacked overlay line'; exit 1; }
check "convert stacked line" "0" "$($L line convert ov --fast >/dev/null 2>&1; echo $?)"
check "stacked fast line keeps overlay file" "overlay-file" "$(cat "$OV/ov.txt" 2>&1)"
check "stacked fast line is clean" "" "$(cd "$OV" && $L status --porcelain 2>&1)"
$L line delete -D ov >/dev/null 2>&1
# Converting a fast line back to a classic folder keeps its warm cache.
check "show --folder restores classic folder" "0" "$($L line show c --folder >/dev/null 2>&1; echo $?)"
check "restored folder has real cache dir" "yes" "$([ -d "$C/target" ] && [ ! -L "$C/target" ] && echo yes || echo no)"
check "restored cache keeps its files" "built" "$(cat "$C/target/debug/out" 2>&1)"
check "line delete at the first try" "0" "$($L line delete -D c >/dev/null 2>&1; echo $?)"
check "the deleted line has no folder" "no" "$([ -e "$C" ] && echo yes || echo no)"
if [ $fails -eq 0 ]; then
  echo "PASS: a classic line becomes a fast line"
else
  echo "FAIL: $fails checks" >&2; exit 1
fi
