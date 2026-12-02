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
eq "tracked link selects receipt v2" 'layr-times 2' "$(head -1 out/.layr-times)"
ok "receipt records the link's own time, target and name" python3 -I - <<'PY'
import os
from pathlib import Path
sec, nsec = divmod(os.lstat('active').st_mtime_ns, 10**9)
assert f'L {sec} {nsec} 4 left active' in Path('out/.layr-times').read_text().splitlines()
PY
l line new topic main >/dev/null
eq "current reader takes link-sensitive output" left "$(cat "$P/topic/out/result")"
if [ -n "${LAYR_060:-}" ]; then
    # 0.60.0 reads a receipt with another header as one without rows: it gives no file an older time, as for any
    # receipt that it cannot read (it never gives a newer one). It needs no refusal to stay as safe as with format 1.
    "$LAYR_060" line new legacy main
    eq "legacy reader created the destination sources" left "$(readlink "$P/legacy/active")"
fi
finish
