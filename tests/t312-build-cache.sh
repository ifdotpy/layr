#!/bin/bash
# ci: macos overlayfs
# Native stateless build cache (`layr build-cache` and `layr-cc` multicall wrapper):
# verifies C/C++ cold miss -> L1 direct hit -> depfile target rewrite -> header invalidation ->
# stats --json -> gc --limit -> passthrough link.
. "$(dirname "$0")/lib.sh"

CC_BIN=$(command -v cc || command -v clang || true)
[ -n "$CC_BIN" ] || { echo "$(basename "$0") (no C compiler): 0 passed, 0 failed"; exit 0; }

export LAYR_BUILD_CACHE_DIR="$T/bc"
unset LAYR_BUILD_CACHE_S3_BUCKET LAYR_BUILD_CACHE_S3_ENDPOINT SCCACHE_BUCKET SCCACHE_ENDPOINT ATTAR_SHARED_SCCACHE

mkdir -p "$T/bin" "$T/work"
ln -s "$LAYR" "$T/bin/layr-cc"
LAYR_CC="$T/bin/layr-cc"

cat > "$T/work/inc.h" <<'H'
#define ANSWER 41
H
cat > "$T/work/main.c" <<'C'
#include "inc.h"
int compute(void) { return ANSWER + 1; }
C

# 1. Cold miss via `layr-cc` multicall.
"$LAYR_CC" "$CC_BIN" -O2 -MMD -MF "$T/work/a.o.d" -c "$T/work/main.c" -o "$T/work/a.o"
ok "cold C compile produced object" test -f "$T/work/a.o"
ok "cold C compile produced depfile" test -f "$T/work/a.o.d"

# 2. Direct L1 hit after deleting object.
rm -f "$T/work/a.o"
"$LAYR_CC" "$CC_BIN" -O2 -MMD -MF "$T/work/a.o.d" -c "$T/work/main.c" -o "$T/work/a.o"
ok "direct L1 hit restored object" test -f "$T/work/a.o"

# 3. Preprocessor hit for a second output path rewrites depfile target.
"$LAYR" build-cache exec -- "$CC_BIN" -O2 -MMD -MF "$T/work/b.o.d" -c "$T/work/main.c" -o "$T/work/b.o"
ok "second output path restored object" test -f "$T/work/b.o"
ok "depfile target rewritten to b.o" grep -q "b.o:" "$T/work/b.o.d"

# 4. Header edit invalidates cache cleanly.
printf '#define ANSWER 99\n' > "$T/work/inc.h"
"$LAYR_CC" "$CC_BIN" -O2 -MMD -MF "$T/work/a.o.d" -c "$T/work/main.c" -o "$T/work/a.o"

STATS=$("$LAYR" build-cache stats --json)
ok "stats reports 2 misses" python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['misses']==2, d" "$STATS"
ok "stats reports 2 L1 hits" python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['l1_hits']==2, d" "$STATS"
ok "stats reports 1 direct hit" python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['direct_hits']==1, d" "$STATS"

# 5. GC trims entries to limit.
GC_OUT=$("$LAYR" build-cache gc --limit 1)
ok "gc removed cached entries" grep -q "removed [1-9]" <<<"$GC_OUT"

# 6. Passthrough on link command works cleanly.
cat > "$T/work/driver.c" <<'C'
int compute(void);
int main(void) { return compute() == 100 ? 0 : 1; }
C
"$LAYR_CC" "$CC_BIN" "$T/work/a.o" "$T/work/driver.c" -o "$T/work/app"
ok "linked binary executes with updated header value" "$T/work/app"

STATS2=$("$LAYR" build-cache stats --json)
ok "stats tracks C/C++ passthrough and L2 diagnostic counters" python3 -c "import json,sys; d=json.loads(sys.argv[1]); assert d['passthrough']==1 and d['passthrough_ccpp']==1 and d['l2_errors']==0 and d['l2_down_skips']==0, d" "$STATS2"

finish
