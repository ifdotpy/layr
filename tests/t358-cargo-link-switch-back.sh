#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

cargo_link_fixture
echo 'fn main() {}' > src/bin/direct.rs
start_project
build_bins
l save --overlays -q
ln -sfn right.txt active.txt
# Force the intermediate build, as Cargo may still watch left.txt.
cargo clean --offline -p demo
build_bins
eq "intermediate executable read right" right "$(target/debug/demo)"
ln -sfn left.txt active.txt
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
eq "link has the same target as at the first save" left.txt "$(readlink active.txt)"
build_bins
eq "the executable follows the restored link" left "$(target/debug/demo)"
eq "only the unit built during the detour rebuilt" "$(printf 'demo built\ndirect fresh')" "$(bin_freshness)"
finish
