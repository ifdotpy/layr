#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

make_link_fixture
echo ignored >> .gitignore
start_project
for topic in outside ignored staged; do l line new "$topic" main >/dev/null; done
mkdir -p out
make
# The donor's cache holds the file that the staged line's link will lead to.
echo staged > out/staged
l save --overlays -q
for topic in outside ignored staged; do
    cd "$P/$topic"
    case $topic in
        outside) end=$T/external-input ;;
        ignored) end=ignored ;;
        # A new end that only the incoming cache would supply (a file of `out`).
        staged) end=out/staged ;;
    esac
    [ "$topic" = staged ] || echo different > "$end"
    ln -sfn "$end" active
    l save -am 'test(cache): Change link input' -q
    l merge main --overlays-only
    no "$topic input declines the incoming folder" test -e out/result
    # A separate doctor process reads the persisted decision.
    l doctor --json > "$T/doctor.json" || test "$?" = 1
    ok "$topic decision records link-outside for this line and folder" python3 -I - "$T/doctor.json" <<'PY'
import json, sys
rows = json.load(open(sys.argv[1]))
assert any(row['id'] == 'take.link-outside' and '] out: ' in row['text'] for row in rows), rows
PY
done
finish
