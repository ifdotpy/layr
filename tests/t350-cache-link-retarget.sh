#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

# A receipt for the old link arrives after the destination has committed the new link.
make_link_fixture
printf 'left: seed\n\tcp seed left\n' >> Makefile
echo regenerated > seed
start_project
l line new topic main >/dev/null
mkdir -p out
cp left out/result
# The old end is a generated source with a pending rebuild. Advancing it would hide that rebuild.
touch -t 200101010000 left right
touch -t 200201010000 seed
touch -h -t 200101010000 active
l save --overlays -q
cd "$P/topic"
ln -sfn right active
l save -am 'test(cache): Select right' -q
l merge main --overlays-only
eq "the folder was taken before make ran" left "$(cat out/result)"
eq "the taker reads the new input" right "$(cat active)"
ok "the old end still needs regeneration" bash -c 'make -q left; test $? -eq 1'
make out/result
eq "make rebuilt from the new end" right "$(cat out/result)"
make left
eq "make regenerated the former end" regenerated "$(cat left)"
finish
