#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

portable_output
mkdir v1 v2
echo one > v1/leaf
echo two > v2/leaf
ln -s v1 current
printf 'out/result: current/leaf\n\tcp $< $@\n' > Makefile
start_project
l line new topic main >/dev/null
mkdir -p out
make
l save --overlays -q
cd "$P/topic"
ln -sfn v2 current
l save -am 'test(cache): Select second folder' -q
l merge main --overlays-only
eq "the transferred output was built from v1" one "$(cat out/result)"
make
eq "make rebuilt from the leaf below the new directory link" two "$(cat out/result)"
finish
