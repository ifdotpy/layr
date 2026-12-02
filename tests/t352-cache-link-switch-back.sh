#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

make_link_fixture
start_project
mkdir -p out
make
l save --overlays -q
l line new unchanged main >/dev/null
ok "unchanged link stays warm in the new line" make -C "$P/unchanged" -q
eq "an unchanged link retains its lstat time" "$(mtime_ns active)" "$(mtime_ns "$P/unchanged/active")"
ln -sfn right active
make -B
ln -sfn left active
# Fixed, distinct times reproduce the switch after the build without a sleep.
touch -t 200101010000 left right
touch -t 200201010000 out/result
touch -h -t 200301010000 active
before=$(mtime_ns left)
l save --overlays -q
eq "saving does not change the live end time" "$before" "$(mtime_ns left)"
l line new topic main >/dev/null
cd "$P/topic"
eq "the saved intermediate build was taken" right "$(cat out/result)"
make
eq "make rebuilt after a switch back between saves" left "$(cat out/result)"
# Establish a known-correct cache for the next-generation warmth control.
make -B
l save --overlays -q
l line new next topic >/dev/null
cd "$P/next"
eq "next take has the corrected output" left "$(cat out/result)"
ok "the repaired build stays warm on the next take" make -q
finish
