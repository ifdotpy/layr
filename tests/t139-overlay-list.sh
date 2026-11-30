#!/bin/bash
# ci: macos overlayfs
# Listing includes public, hidden and cache overlays, but not removed cache overlays.
. "$(dirname "$0")/lib.sh"

sample "$T/src"
printf 'target regenerable\n' > "$T/src/.layrattributes"
l init p --from "$T/src" -q >/dev/null || exit 1
cd "$LAYR_ROOT/projects/p/lines/main"
l protect main --remove >/dev/null 2>&1 || true
l overlay create public -q || exit 1
l overlay create private --hidden -q || exit 1
l overlay set private --parent public >/dev/null || exit 1
# Caches are saved in the view of main only (docs/overlays.md section 1, caches per view).
mkdir -p target
printf cache > target/result
l save --overlays -q || exit 1
# A second cache is removed while its overlay project still exists.
printf 'other regenerable\n' >> .layrattributes
printf 'other/\n' >> .gitignore
l save --overlays --folder other -q >/dev/null || exit 1
mkdir -p other
printf removed > other/result
l save --overlays -q || exit 1
l overlay remove "$(overlay other)" >/dev/null || exit 1
# Its states wait for `gc --repair` (a plain gc reports them), so the garbage check at the end stays clean.
l gc --repair -q >/dev/null
l overlay use private >/dev/null || exit 1
# A replica can know a public overlay descriptor before receiving its project.
python3 - "$LAYR_ROOT/projects/p/meta/db/layr.sqlite" <<'PYFIXTURE'
import json, os, sqlite3, sys
with sqlite3.connect(sys.argv[1]) as db:
    value = {'hidden': False, 'owner': os.getuid(), 'mode': 'follow', 'root': ''}
    db.execute('INSERT INTO config(key, value, ord) VALUES (?, ?, ?)',
               ('overlay.offline', json.dumps(value), 'fixture'))
PYFIXTURE
l overlay list --json > "$T/list.json" || exit 1
ok "overlay list JSON matches the golden fields" env TG="$TG" python3 - "$T/list.json" <<'PY'
import json, os, sys
with open(sys.argv[1]) as f:
    rows = json.load(f)
tg = os.environ['TG']
assert [r['name'] for r in rows] == sorted(['offline', 'private', 'public', tg]), rows
by_name = {r['name']: r for r in rows}
for row in rows:
    assert set(row) == {'name', 'mode', 'hidden', 'owner', 'readers', 'shown', 'kind', 'properties', 'folder', 'state', 'saved'}, row
    assert row['kind'] == ('cache' if row['folder'] else 'patches'), row
    assert isinstance(row['owner'], int) and isinstance(row['readers'], list), row
    assert row['mode'] == 'follow', row
assert by_name['offline']['readers'] == [] and by_name['offline']['saved'] is None, by_name['offline']
assert by_name['private']['hidden'] and by_name['private']['shown'], by_name['private']
assert by_name['private']['properties'] == {'history': 'all', 'quiet': False, 'merge': 'three-way', 'prune': 'auto'}
assert not by_name['public']['hidden'] and by_name['public']['shown'], by_name['public']
assert by_name['public']['properties'] == {'history': 'all', 'quiet': False, 'merge': 'three-way', 'prune': 'auto'}
cache = by_name[tg]
assert cache['folder'] == 'target' and cache['state'] == 'cache', cache
assert cache['properties'] == {'history': 1, 'quiet': True, 'merge': 'union-theirs', 'prune': 'auto', 'platform': tg.split('.', 1)[1], 'trust': 'protected'}, cache
assert 'size' not in cache and isinstance(cache['saved'], str), cache
PY
# Measure 12 bytes of output plus the required provenance, excluding source-time metadata.
rm -f target/.layr-times
mkdir -p target/nested
printf payload > target/nested/extra
l overlay list --json --size > "$T/sized.json" || exit 1
ok "explicit size measures the cache" env TG="$TG" python3 - "$T/sized.json" <<'PY_SIZE'
import json, os, sys
with open(sys.argv[1]) as f:
    rows = json.load(f)
cache = next(r for r in rows if r['name'] == os.environ['TG'])
assert type(cache['size']) is int and cache['size'] == len(b'cache') + len(b'payload') + os.path.getsize('target/.layr-cache-location'), cache
assert all('size' not in r for r in rows if r['folder'] is None), rows
PY_SIZE
out=$(l overlay list)
has "text listing shows the kind of a patches overlay" 'kind=patches' "$out"
has "and of a cache" 'kind=cache folder=target' "$out"
has "text listing shows the cache folder" 'folder=target' "$out"
has "default text leaves size uncomputed" $'cache\t-\tsaved ' "$out"
sized=$(l overlay list --size)
no "explicit text size is computed" test "$sized" = "$out"
rm -f target/result target/nested/extra
rmdir target/nested
l overlay list --size --json > "$T/empty.json" || exit 1
ok "an empty cache measures only its provenance" env TG="$TG" python3 - "$T/empty.json" <<'PY_EMPTY'
import json, os, sys
with open(sys.argv[1]) as f:
    rows = json.load(f)
assert next(r for r in rows if r['name'] == os.environ['TG'])['size'] == os.path.getsize('target/.layr-cache-location'), rows
PY_EMPTY
eq "removed cache is absent from text listing" 0 "$(printf '%s\n' "$out" | grep -c "$(overlay other)")"
finish
