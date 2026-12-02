#!/bin/bash
# ci: macos overlayfs
. "$(dirname "$0")/lib.sh"
set -e
. "$(dirname "$0")/cache-receipt-lib.sh"

portable_output
echo first > 'a file'
start_project
mkdir -p out
echo data > out/result
if [ -n "${LAYR_060:-}" ]; then
    "$LAYR_060" save --overlays -q
    cp out/.layr-times "$T/v1"
    l line new oldwriter main >/dev/null
    eq "current reader takes a 0.60.0 receipt" data "$(cat "$P/oldwriter/out/result")"
    echo another > out/extra
fi
l save --overlays -q
# The complete byte sequence includes the order, path with a space and final newline.
ok "link-free receipt is byte-identical to v1" python3 -I - <<'PY'
from pathlib import Path
import hashlib
rows = [b"layr-times 1\n"]
for name in (".gitignore", ".layrattributes", "a file"):
    path = Path(name)
    data = path.read_bytes()
    sec, nsec = divmod(path.stat().st_mtime_ns, 10**9)
    blob = hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()
    rows.append(f"{sec} {nsec} {len(data)} {blob} {name}\n".encode())
assert Path("out/.layr-times").read_bytes() == b"".join(rows)
PY
l line new topic main >/dev/null
eq "current reader takes v1 output" data "$(cat "$P/topic/out/result")"
if [ -n "${LAYR_060:-}" ]; then
    ok "both writers produced identical receipt bytes" cmp "$T/v1" out/.layr-times
    "$LAYR_060" line new legacy main
    eq "0.60.0 takes link-free output in the same store" data "$(cat "$P/legacy/out/result")"
fi
finish
