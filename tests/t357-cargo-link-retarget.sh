#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

# Red-team finding 4. Both binaries initially read left.txt, only one through a link.
cargo_link_fixture
echo 'fn main() { print!("{}", include_str!("../../left.txt")); }' > src/bin/direct.rs
start_project
build_bins
eq "donor selected the original link" left "$(target/debug/demo)"
l save --overlays -q
l line new unchanged main >/dev/null
cd "$P/unchanged"
build_bins
eq "an unchanged moved copy keeps both units fresh" "$(printf 'demo fresh\ndirect fresh')" "$(bin_freshness)"
cd "$P/main"
ln -sfn right.txt active.txt
l save -am 'test(cache): Retarget tracked input' -q
l save --overlays -q
l line new topic main >/dev/null
cd "$P/topic"
eq "line new installed the committed link" right.txt "$(readlink active.txt)"
build_bins
eq "the copied build prints the new end" right "$(target/debug/demo)"
eq "the direct consumer prints the old end" left "$(target/debug/direct)"
eq "only the unit that watched through the link rebuilt" "$(printf 'demo built\ndirect fresh')" "$(bin_freshness)"
finish
