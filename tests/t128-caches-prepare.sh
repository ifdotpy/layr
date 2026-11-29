#!/bin/bash
# ci: macos overlayfs
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# save --overlays makes the snapshot of the working folder and its compare with the head before the
# project lock (issue #194). Under the lock it uses them when the folder did not change since; a
# folder that changed after the prepare step (LAYR_TEST_SAVE_PAUSE_MS) is saved as it is then.
. "$(dirname "$0")/lib.sh"

sample $T/src
printf 'target regenerable cache-portable\n' > $T/src/.layrattributes
l init p --from $T/src -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
cd $P/main || exit 1
l protect main >/dev/null 2>&1 || true
head=$(l rev-parse head)
saved() { l rev-parse "$(printf '%s\n' "$1" | awk '$1 == "main" { print $2 }' | tail -1)"; }

# 1. A protected line with no changes since its head gives its caches to the head.
mkdir -p target/release; echo bin1 > target/release/x
out=$(LAYR_TRACE=1 l save --overlays 2>&1)
eq "the caches go to the head" "$head" "$(saved "$out")"
# APFS captures the folder before the lock (read policy Capture), so no separate prepared state is made there.
[ "$(uname -s)" = Darwin ] && has "the folder is captured before the lock" "APFS clone" "$(printf '%s\n' "$out" | sed '/store lock taken: p$/q')"
l line new -q warm main >/dev/null
eq "a new line from main has the cache" bin1 "$(cat $P/warm/target/release/x)"
# A check of the head (`try --check`, as a merge runs it) starts with the same warm cache.
l config check.warm "cat target/release/x > $T/check-cache"
l try -q "$head" --check warm >/dev/null 2>&1
eq "a try check starts with the cache of its state" bin1 "$(cat $T/check-cache 2>/dev/null)"

# 2. New times on tracked files are no change: the caches still go to the head.
echo bin2 > target/release/x
touch notes.txt src/main.rs
eq "new times keep the head" "$head" "$(saved "$(l save --overlays 2>&1)")"

# 3. A tracked file that changes after the prepare step: the state under the lock has the change.
echo bin3 > target/release/x
LAYR_TEST_SAVE_PAUSE_MS=3000 l save --overlays >$T/late.out 2>&1 &
pid=$!
sleep 1
echo late >> notes.txt
wait $pid
eq "the save succeeds" 0 "$?"
late=$(saved "$(cat $T/late.out)")
ok "the caches go to a new state" test "$late" != "$head"
has "the new state has the change made after the prepare step" late "$(l show "$late:notes.txt" 2>&1)"
eq "no prepared state stays in the work folder" "" "$(ls -A "$LAYR_ROOT/projects/p/meta/work" 2>/dev/null | grep -v '^prepared-' )"
ok "gc finds no leak" l gc -q
finish
