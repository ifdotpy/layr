#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

portable_output
echo 'zz regenerable cache-portable' >> .layrattributes
echo 'zz/' >> .gitignore
echo x > input.txt
printf 'out/result: input.txt\n\tcp $< $@\n' > Makefile
start_project
mkdir -p out zz
make
echo initial > zz/output
l save --overlays -q
l config "overlay.$(overlay zz).timed-files" '[]'
l line new recipient main >/dev/null
l line new admission main >/dev/null
ok "matching suppliers keep make fresh before the change" make -C "$P/recipient" -q
cp -p input.txt "$T/original"
echo y > input.txt
l save -am 'test(cache): Change input' -q
echo updated > zz/output
l save --overlays --folder zz -q
cp -p "$T/original" input.txt
l save -am 'test(cache): Restore input' -q
l line new topic main >/dev/null
(cd "$P/recipient" && l merge main)
for topic in topic recipient; do
    cd "$P/$topic"
    eq "$topic took the updated empty supplier" updated "$(cat zz/output)"
    ok "$topic has the original result" cmp input.txt out/result
    ok "$topic kept the nonempty supplier's input time" make -q
done

# Only zz arrives in this merge. Its receipt must not bump a file for which no other
# arriving supplier will restore the old time during reconciliation.
cd "$P/admission"
echo local > out/local
echo different > input.txt
touch -t 200101010000 input.txt
before=$(mtime_ns input.txt)
l merge main --overlays-only
eq "only the empty supplier arrived" updated "$(cat zz/output)"
eq "the local cache was kept" local "$(cat out/local)"
eq "admission of an empty supplier leaves the input time alone" "$before" "$(mtime_ns input.txt)"

# A declaration that is no list of paths in the line times the supplier in full, and doctor names it.
cd "$P/main"
l config "overlay.$(overlay zz).timed-files" '["../bad"]'
l line new invalid main >/dev/null
has "doctor names the invalid declaration" "times.declaration-invalid" "$(cd "$P/invalid" && l doctor --json || true)"
finish
