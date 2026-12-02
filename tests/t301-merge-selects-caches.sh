#!/bin/bash
# ci: macos overlayfs canary canary-npm-floor
# A merge takes one whole cache per folder or keeps its own (docs/cache-overlays.md, section 5): a cold folder, and a
# folder whose saved cache is older and unchanged, take the incoming cache; a folder with output of its own keeps it.
# No union, and a merge saves no cache.
. "$(dirname "$0")/lib.sh"
release_cargo

sample $T/src
echo 'target regenerable cache-portable' > $T/src/.layrattributes
l init p --from $T/src -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
cd $P/main
l protect main --remove >/dev/null 2>&1 || true
clear_cache_output target; mkdir -p target/debug; echo main0 > target/debug/x
l save --overlays -q
states() { l overlay log $TG | grep -c .; }

# work <line> <x>: a line from main with a saved change and a saved cache that holds <x> and a file of its own.
work() {
    l line new $1 main >/dev/null
    cd $P/$1
    echo $1 > $1.txt; l add $1.txt; l save -m "$1 work" -q
    echo $2 > target/debug/x; echo $1 > target/debug/$1
    l save --overlays -q
    cd $P/main
}

# 1. Main's cache is older than the incoming one and nothing changed since its save: main takes it whole.
work ff ff1
out=$(l merge ff 2>&1)
has "a clean older cache takes the incoming one" "Took cache target" "$out"
eq "main has the incoming file" ff1 "$(cat target/debug/x)"
ok "and the incoming line's own file" test -f target/debug/ff
# A folder that a take filled takes the next newer cache too.
work ff2 ff2
has "a taken cache takes the next one" "Took cache target" "$(l merge ff2 2>&1)"
eq "main has its file" ff2 "$(cat target/debug/x)"
# 1b. A rewrite with matching bytes takes if the metadata can be verified. OverlayFS can give a copied-up parent
# a new ctime and birth time, and reports a synthetic link count for a merged directory.
if [ "$(uname -s)" = Linux ]; then
    saved=$(l overlay log "$TG" -n 1 --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])') || exit 1
    saved="$LAYR_ROOT/projects/p/meta/overlays/$TG/states/$saved/debug"
    cutoff=$(l overlay log "$TG" --ops --json | python3 -c 'import json,sys; print(next(r["time"] for r in json.load(sys.stdin) if r["op"] == "cache.take"))') || exit 1
fi
work same same1
cp target/debug/x "$T/x"; cat "$T/x" > target/debug/x
keep_reason=
if [ "$(uname -s)" = Linux ]; then
    keep_reason=$(python3 -I - "$saved" "$cutoff" <<'PYTEST'
import errno, os, subprocess, sys
from pathlib import Path

live, saved = Path("target/debug"), Path(sys.argv[1])
cutoff_ns = int(sys.argv[2]) * 1_000_000
identity = lambda path: subprocess.check_output(["stat", "-c", "%i %h %w", path])
if os.stat(live).st_ctime_ns >= cutoff_ns and identity(live) != identity(saved):
    print("a rewritten file whose parent no longer matches the saved directory")
    sys.exit(0)

def bare_flags(path):
    try:
        if set(os.listxattr(path)) - {"trusted.layr.origin"}:
            return None
    except OSError as error:
        if error.errno == errno.EOPNOTSUPP:
            return None
        raise
    query = subprocess.run(["lsattr", "-d", path], capture_output=True)
    return query.stdout.split(maxsplit=1)[0] if query.returncode == 0 else None

live_flags, saved_flags = bare_flags(live / "x"), bare_flags(saved / "x")
if live_flags is None or live_flags != saved_flags:
    print("a rewritten file whose metadata does not match the saved file")
PYTEST
    ) || exit 1
fi
out=$(l merge same 2>&1)
if [ -n "$keep_reason" ]; then
    has "$keep_reason keeps" "Kept cache target: it holds output of its own" "$out"
    eq "main keeps the rewritten file" ff2 "$(cat target/debug/x)"
else
    has "a file written again with the saved bytes still takes" "Took cache target" "$out"
    eq "main has the incoming file" same1 "$(cat target/debug/x)"
fi
# The saved bytes written again with a metadata change that no save has keep: an attribute added, the attribute
# removed, a file flag set (each where the file system allows it).
xset() { if [ "$(uname -s)" = Darwin ]; then xattr -w user.layr-test v "$1"; else
    python3 -I -c 'import os,sys; os.setxattr(sys.argv[1], "user.layr-test", b"v")' "$1"; fi; }
xdel() { if [ "$(uname -s)" = Darwin ]; then xattr -d user.layr-test "$1"; else
    python3 -I -c 'import os,sys; os.removexattr(sys.argv[1], "user.layr-test")' "$1"; fi; }
nodump() { if [ "$(uname -s)" = Darwin ]; then chflags nodump "$1"; else chattr +d "$1"; fi; }
for change in xset xdel nodump; do
    work $change ${change}1
    cp target/debug/x "$T/x"; cat "$T/x" > target/debug/x
    if $change target/debug/x 2>/dev/null; then
        has "the saved bytes written again with $change keep" "Kept cache target" "$(l merge $change 2>&1)"
    fi
    l save --overlays -q
done
work other other1
echo other2 > target/debug/x
has "a file written again with other bytes keeps" "Kept cache target" "$(l merge other 2>&1)"
eq "the rewritten file stays" other2 "$(cat target/debug/x)"
# 1c. A folder with a new time is no output when it is the saved folder with the saved names (case 5: cargo links a
# binary again). A folder with an entry less keeps, and so do two folders swapped with the saved names: their old
# files are not checked, the folders are not the saved ones. An old folder time that no save has keeps, and so do two
# pairs of hard links with the same bytes whose names were swapped, and a file at the top renamed over a file with the
# same bytes and time, or deleted (the top's own times are Layr's).
mkdir -p target/debug/sub target/stash/sub target/hl; echo s > target/debug/sub/s; echo other > target/stash/sub/s
echo h > target/hl/a; ln target/hl/a target/hl/b; echo h > target/hl/c; ln target/hl/c target/hl/d
echo t > target/top-a; echo t > target/top-b
touch -d 2001-01-01 target/hl/a target/hl/c target/top-a target/top-b
l save --overlays -q
work top top1
mv target/top-a target/top-b
has "a file at the top renamed over another keeps" "Kept cache target" "$(l merge top 2>&1)"
no "the renamed file stays gone" test -e target/top-a
echo t > target/top-a; touch -d 2001-01-01 target/top-a; l save --overlays -q
n=0
for also in : "touch target/debug/sub"; do
    n=$((n + 1)); work top-rm$n top-rm$n
    rm target/top-a; $also
    has "a file deleted at the top keeps ($also)" "Kept cache target" "$(l merge top-rm$n 2>&1)"
    no "the deleted file stays gone ($also)" test -e target/top-a
    echo t > target/top-a; touch -d 2001-01-01 target/top-a; l save --overlays -q
done
work old-dir old-dir1
touch -d 2001-01-01 target/debug/sub
has "a folder with an old time that no save has keeps" "Kept cache target" "$(l merge old-dir 2>&1)"
eq "the old folder time stays" 2001-01-01 "$(date -r target/debug/sub +%F)"
l save --overlays -q
work links links1
mv target/hl/b target/hl/t && mv target/hl/c target/hl/b && mv target/hl/t target/hl/c
has "hard links with swapped names keep" "Kept cache target" "$(l merge links 2>&1)"
ok "the swapped links stay" test target/hl/a -ef target/hl/c
l save --overlays -q
work gone gone1
rm target/debug/sub/s
has "a folder with an entry removed keeps" "Kept cache target" "$(l merge gone 2>&1)"
echo s > target/debug/sub/s; l save --overlays -q
work swap swap1
mv target/debug/sub target/swap && mv target/stash/sub target/debug/sub && mv target/swap target/stash/sub
has "two folders swapped with the saved names keep" "Kept cache target" "$(l merge swap 2>&1)"
eq "the swapped folder stays" other "$(cat target/debug/sub/s)"
l save --overlays -q

# 2. Main saved a cache of its own after the line started: main keeps its cache, and the merge saves none.
work div div1
echo main2 > target/debug/x; echo m > target/debug/mainonly
l save --overlays -q
before=$(states)
out=$(l merge div 2>&1)
has "a diverged cache keeps its own" "Kept cache target" "$out"
eq "main keeps its file" main2 "$(cat target/debug/x)"
ok "and its own file" test -f target/debug/mainonly
no "no union: the incoming line's own file is not copied" test -e target/debug/div
eq "the merge saves no cache" "$before" "$(states)"

# 3. Main's cache is older than the incoming one, but the folder holds unsaved output: main keeps it.
work dirty dirty1
echo unsaved > target/debug/u
out=$(l merge dirty 2>&1)
has "a folder with unsaved output keeps it" "Kept cache target" "$out"
eq "the unsaved file stays" unsaved "$(cat target/debug/u)"
eq "and main's file" main2 "$(cat target/debug/x)"

# 3b. Output unpacked with old times at the top of the folder (an archive restore) is unsaved output too.
l save --overlays -q
work old old1
echo restored > target/restored; touch -d 2001-01-01 target/restored
out=$(l merge old 2>&1)
has "a folder with an entry added at its top keeps it" "Kept cache target" "$out"
eq "the restored file stays" restored "$(cat target/restored)"

# 3c. An archive unpacked into an existing folder keeps its old times; the inode change time still shows it.
l save --overlays -q
work arch arch1
mkdir -p "$T/arch/debug"; echo only > "$T/arch/debug/local-only"; touch -d 2001-01-01 "$T/arch/debug/local-only" "$T/arch/debug"
tar -C "$T/arch" -cf "$T/arch.tar" debug && tar -C target -xf "$T/arch.tar"
out=$(l merge arch 2>&1)
has "a folder with an unpacked archive keeps it" "Kept cache target" "$out"
eq "the unpacked file stays" only "$(cat target/debug/local-only)"

# 3d. A rename after the unsaved build keeps the head: the output written before it is still unsaved.
l line new tgt main >/dev/null
cd $P/tgt
echo t > tgt.txt; l add tgt.txt; l save -m "tgt work" -q
echo t1 > target/debug/x; l save --overlays -q
l line new up tgt >/dev/null
(cd $P/up && echo u > target/debug/x && l save --overlays -q)
echo late > target/debug/late
l line rename tgt tgt2 >/dev/null
out=$(cd $P/tgt && l merge up --overlays-only 2>&1)
has "a renamed line with unsaved output keeps it" "Kept cache target" "$out"
eq "the unsaved file stays" late "$(cat $P/tgt/target/debug/late)"
cd $P/main

# 4. A cold folder (only its marker) takes the incoming cache.
work cold cold1
clear_cache_output target
out=$(l merge cold 2>&1)
has "a cold folder takes the incoming cache" "Took cache target" "$out"
eq "main has the incoming file" cold1 "$(cat target/debug/x)"
eq "status stays clean" "" "$(l status --short)"
ok "fsck passes" l fsck

# 5. No-op cargo commands after a save leave a fast-forward merge its take: the next build compiles nothing. (Cargo
# writes target/debug/q.d again with the same bytes when a dependency's build script names rerun-if-changed.) On
# btrfs, where a save is a snapshot that keeps the folder's inode and birth time, the test build also gives `a` a
# feature, so build and test each link their own unit of bin q to target/debug/q again: a new folder time and new
# inode times, no new output. (Elsewhere the saved folder is a copy, and a merge after that keeps.)
mkdir -p $T/q/src $T/q/a/src $T/q/tests
printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' q > $T/q/Cargo.toml
printf '[dependencies]\na = { path = "a" }\n' >> $T/q/Cargo.toml
printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n[features]\nx = []\n' a > $T/q/a/Cargo.toml
if [ "$(uname -s)" = Linux ] && [ "$(stat -f -c %T "$LAYR_ROOT")" = btrfs ]; then
    printf '[dev-dependencies]\na = { path = "a", features = ["x"] }\n' >> $T/q/Cargo.toml
    echo '#[test] fn t() {}' > $T/q/tests/t.rs
fi
echo 'fn main() { println!("cargo:rerun-if-changed=build.rs"); }' > $T/q/a/build.rs
echo 'pub fn a() {}' > $T/q/a/src/lib.rs
echo 'fn main() { a::a() }' > $T/q/src/main.rs
printf 'target/\nCargo.lock\n' > $T/q/.gitignore; echo 'target regenerable' > $T/q/.layrattributes
l init q --from $T/q -q >/dev/null
Q=$LAYR_ROOT/projects/q/lines
cd $Q/main
l protect main --remove >/dev/null 2>&1 || true
noop() { cargo build --offline 2>&1 && cargo test --no-run --offline 2>&1; }
noop >/dev/null || exit 1
l save --overlays -q
l line new qt main >/dev/null
cd $Q/qt
echo 'fn main() { a::a(); println!("qt") }' > src/main.rs; l save -a -m "qt work" -q
noop >/dev/null || exit 1
l save --overlays -q
noop >/dev/null && cd $Q/main && noop >/dev/null || exit 1
if [ "$(uname -s)" = Darwin ]; then
    # Cargo copies target/debug/q again on each build (no hard link), and an APFS save copies the folder: it keeps.
    has "no-op cargo commands keep the folder on APFS" "Kept cache target" "$(l merge qt 2>&1)"
    ok "the next build and test build succeed" noop
else
    has "no-op cargo commands keep a fast-forward take" "Took cache target" "$(l merge qt 2>&1)"
    out=$(noop); rc=$?
    [ "$rc" = 0 ] || printf '%s\n' "$out" >&2
    eq "the next build and test build succeed and compile nothing" "0 0" "$rc $(printf '%s\n' "$out" | grep -c Compiling)"
fi


# 6. A build finishes a write after the capture of a save and before its record: the saved cache lacks it, so a
# fast-forward keeps the folder (the cutoff is the start of the capture, not the record).
cd $P/main
l save --overlays -q
echo pre > target/debug/x
mkdir -p $T/cached
LAYR_TEST_SAVE_CACHED_BARRIER=$T/cached l save --overlays -q &
pid=$!
for _ in $(seq 300); do [ -e $T/cached/ready ] && break; sleep 0.1; done
ok "the save holds after its capture" test -e $T/cached/ready
echo late > target/debug/x
sleep 0.1
touch $T/cached/release
wait $pid
eq "the save succeeds" 0 "$?"
l line new lateff main >/dev/null
(cd $P/lateff && echo lateff > target/debug/x && l save --overlays -q)
out=$(l merge lateff --overlays-only 2>&1)
has "a write after the capture keeps the folder" "Kept cache target" "$out"
eq "the late write stays" late "$(cat target/debug/x)"
# 6c. A named save after it saves the folder again: its saved part lacks the late write.
echo named > named.txt; l add named.txt; l save -m "named after a late write" -q
l line new fromnamed main >/dev/null
eq "a line from the named save has the late write" late "$(cat $P/fromnamed/target/debug/x)"
# 6b. A file system that captures the folder before the lock (APFS) keeps the time of that capture.
if [ "$(uname -s)" = Darwin ]; then
    l save --overlays -q
    echo pre > target/debug/x
    mkdir -p $T/prepared
    LAYR_TEST_CACHE_SAVE_BARRIER=$T/prepared l save --overlays -q &
    pid=$!
    for _ in $(seq 300); do [ -e $T/prepared/ready ] && break; sleep 0.1; done
    ok "the save holds after its prepared capture" test -e $T/prepared/ready
    echo prepared > target/debug/x
    sleep 0.1
    touch $T/prepared/release
    wait $pid
    eq "the save succeeds" 0 "$?"
    l line new latepre main >/dev/null
    eq "the saved cache has the bytes of its capture" pre "$(cat $P/latepre/target/debug/x)"
    (cd $P/latepre && echo latepre > target/debug/x && l save --overlays -q)
    has "a write after a capture before the lock keeps the folder" "Kept cache target" "$(l merge latepre --overlays-only 2>&1)"
    eq "the write stays" prepared "$(cat target/debug/x)"
fi

# 7. A take that fails after another folder took its cache (merge --overlays-only): the taken cache's sources that
# it saw with other bytes already look newer, also after a retry that finds it current.
mkdir -p $T/r/src
printf '[package]\nname = "r"\nversion = "0.1.0"\nedition = "2021"\n' > $T/r/Cargo.toml
echo 'fn main() { println!("one") }' > $T/r/src/main.rs
printf 'target/\nzz/\nCargo.lock\n' > $T/r/.gitignore
printf 'target regenerable\nzz regenerable\n' > $T/r/.layrattributes
l init r --from $T/r -q >/dev/null
R=$LAYR_ROOT/projects/r/lines
cd $R/main
l protect main --remove >/dev/null 2>&1 || true
# Section 9e needs a removable zz directory. Create its line before a saved cache can mount there.
l line new rnone main >/dev/null || exit 1
cargo build --offline -q 2>/dev/null || exit 1
mkdir -p zz; echo z0 > zz/f
l save --overlays -q
l line new rsrc main >/dev/null
l line new rdst main >/dev/null
cd $R/rsrc
# zz saves first, with the old source; only target saves after the change, with a source of the same size, so a
# retry that takes zz alone has no receipt that names the change.
echo z1 > zz/f; l save --overlays -q
echo 'fn main() { println!("two") }' > src/main.rs; l save -a -m "two" -q
cargo build --offline -q 2>/dev/null || exit 1
l save --overlays --folder target -q
cd $R/rdst
# A clone keeps old times: without a newer time the incoming build output looks current.
touch -t 200101010000 src/main.rs || exit 1
out=$(LAYR_TEST_CACHE_TAKE_FAIL=zz l merge rsrc --overlays-only 2>&1)
has "the second folder fails" "injected failure" "$out"
eq "the first folder took the incoming cache" two "$(./target/debug/r)"
ok "its source with other bytes is newer than its receipt" test src/main.rs -nt target/.layr-times
out=$(l merge rsrc --overlays-only 2>&1)
has "a retry takes the second folder" "Took cache zz" "$out"
eq "the first cache's build sees this line's source" one "$(cargo run --offline -q 2>/dev/null)"
# 7b. Both folders take their caches, and the first one's receipt changes before the source times are set: the times
# come from the receipt that its take checked.
l line new rdst2 main >/dev/null
cd $R/rdst2
touch -t 200101010000 src/main.rs || exit 1
mkdir -p $T/taken
LAYR_TEST_SAVE_TAKEN_BARRIER=$T/taken l merge rsrc --overlays-only > $T/taken.out 2>&1 &
pid=$!
for _ in $(seq 300); do [ -e $T/taken/ready ] && break; sleep 0.1; done
ok "the merge holds after the first take" test -e $T/taken/ready
ok "the first receipt is kept aside" cp -p target/.layr-times $T/taken/receipt
ok "and removed from the folder" rm target/.layr-times
touch $T/taken/release
wait $pid
eq "the merge succeeds" 0 "$?"
has "it takes the first folder" "Took cache target" "$(cat $T/taken.out)"
has "and the second" "Took cache zz" "$(cat $T/taken.out)"
ok "the source with other bytes stays newer than the first receipt" test src/main.rs -nt $T/taken/receipt
eq "the first cache's build sees this line's source" one "$(cargo run --offline -q 2>/dev/null)"

# 8. A new line whose source folder became a link: the cache's receipt names a file that cannot be checked there, so
# the folder starts cold and the build sees this line's source.
cd $R/main
l line new rlink main >/dev/null
cd $R/rlink
mkdir alt && sed 's/one/two/' src/main.rs > alt/main.rs && touch -t 200101010000 alt/main.rs && rm -r src || exit 1
l save -a -m "drop the source folder" -q
ln -s alt src && l add src alt && l save -m "link the sources" -q || exit 1
l line new rlink2 rlink > $T/rlink2.out 2>&1
cd $R/rlink2
has "the cache starts cold" "starts cold" "$(cat $T/rlink2.out)"
eq "the build sees this line's source" two "$(cargo run --offline -q 2>/dev/null)"

# 9. A named save that captures target refreshes its receipt: target holds a build of `two` and records `two`.
# zz, saved alone, records `two` and a new file that is a link where the merge lands, so zz is refused. Both receipts
# give the source a newer time, and the build sees the line's source.
cd $R/main
l line new rnamed main >/dev/null
l line new rdst3 main >/dev/null
cd $R/rnamed
echo 'fn main() { println!("two") }' > src/main.rs
cargo build --offline -q 2>/dev/null || exit 1
l save -a -m "two, named" -q
eq "the named save records the build's source" "$(git hash-object src/main.rs)" "$(grep ' src/main.rs$' target/.layr-times | cut -d' ' -f4)"
echo 'pub fn extra() {}' > src/extra.rs; echo z3 > zz/f
l save --overlays --folder zz -q
cd $R/rdst3
touch -t 200101010000 src/main.rs && ln -s main.rs src/extra.rs || exit 1
out=$(l merge rnamed --overlays-only 2>&1)
has "the first folder takes its cache" "Took cache target" "$out"
has "the second is refused" "cache zz: not taken" "$out"
eq "the first cache's build sees this line's source" one "$(cargo run --offline -q 2>/dev/null)"

# 9b. The same with a second name for the source (a hard link in the line): it gets the newer time, so zz is taken.
cd $R/main
l line new rdst4 main >/dev/null
cd $R/rdst4
touch -t 200101010000 src/main.rs && ln src/main.rs src/extra.rs || exit 1
out=$(l merge rnamed --overlays-only 2>&1)
has "the first folder takes its cache" "Took cache target" "$out"
has "and the second" "Took cache zz" "$out"
eq "the first cache's build sees this line's source" one "$(cargo run --offline -q 2>/dev/null)"

# 9c. A cache save of a folder with only its marker records no source times; the named save of its first output
# records them (a line takes no output whose sources are unknown), so a merge takes it and the build sees the line's
# source.
cd $R/main
l line new rcold main >/dev/null
l line new rdst5 main >/dev/null
cd $R/rcold
clear_cache_output target; l save --overlays --folder target -q
no "a folder with only its marker gets no receipt" test -e target/.layr-times
echo 'fn main() { println!("six") }' > src/main.rs
cargo build --offline -q 2>/dev/null || exit 1
l save -a -m "six, named" -q
ok "the named save of its first output records them" test -s target/.layr-times
cd $R/rdst5
touch -t 200101010000 src/main.rs || exit 1
has "a merge takes it" "Took cache target" "$(l merge rcold --overlays-only 2>&1)"
eq "the build sees this line's source" one "$(cargo run --offline -q 2>/dev/null)"

# 9d. A named save of a folder whose output is gone but whose receipt of an earlier build stayed drops that receipt; the
# first output after it gets its own.
cd $R/main
l line new rleft main >/dev/null
cd $R/rleft
ok "the folder has the receipt of main's build" test -s target/.layr-times
for e in target/* target/.rustc_info.json; do rm -rf "$e"; done
echo left > left.txt; l add left.txt; l save -m "left" -q
no "the named save drops the receipt of the earlier build" test -e target/.layr-times
echo 'fn main() { println!("seven") }' > src/main.rs
cargo build --offline -q 2>/dev/null || exit 1
l save -a -m "seven" -q
eq "the first output gets its own receipt" "$(wc -c < src/main.rs | tr -d " ")" "$(grep ' src/main.rs$' target/.layr-times | cut -d' ' -f3)"

# A receipt that cannot be dropped fails the named save, so no capture carries it to a later build (root writes
# anyway).
if [ "$(id -u)" != 0 ]; then
    cd $R/main
    l line new rro main >/dev/null
    cd $R/rro
    for e in target/* target/.rustc_info.json; do rm -rf "$e"; done
    chmod a-w target && echo ro > ro.txt && l add ro.txt || exit 1
    out=$(l save -m "ro" 2>&1); rc=$?
    chmod u+w target
    no "a named save that cannot drop the old receipt fails" test "$rc" = 0
    has "it names the reason" "source file times of the caches not recorded" "$out"
    chmod a-w target
    out=$(l save --overlays 2>&1); rc=$?
    chmod u+w target
    no "so does a cache save" test "$rc" = 0
    has "with the reason" "source file times of the caches not recorded" "$out"
fi

# 9e. A named save that saves nothing records no receipt. A cache path that is a file now leaves the receipt of the
# other folder in place.
cd $R/rnone
clear_cache_output target; l save --overlays --folder target -q
cargo build --offline -q 2>/dev/null || exit 1
l save -m "nothing" -q >/dev/null 2>&1
no "a save of nothing records no receipt" test -e target/.layr-times
rm -rf zz && echo file > zz || exit 1
echo 'fn main() { println!("eight") }' > src/main.rs
cargo build --offline -q 2>/dev/null || exit 1
l save -a -m "eight" -q || exit 1
eq "the named save records the receipt of target" "$(wc -c < src/main.rs | tr -d " ")" "$(grep ' src/main.rs$' target/.layr-times | cut -d' ' -f3)"

# 9f. 9d on a line with an overlay in its view (a stacked save).
cd $R/main
l overlay create rx -q >/dev/null || exit 1
l line new rstk main >/dev/null
cd $R/rstk
l overlay use rx -q || exit 1
ok "the folder has the receipt of main's build" test -s target/.layr-times
for e in target/* target/.rustc_info.json; do rm -rf "$e"; done
echo stk > stk.txt; l add stk.txt; l save -m "stk" -q
no "a stacked named save drops the receipt of the earlier build" test -e target/.layr-times
echo 'fn main() { println!("nine") }' > src/main.rs
cargo build --offline -q 2>/dev/null || exit 1
l save -a -m "nine" -q
eq "and records the receipt of the first output" "$(wc -c < src/main.rs | tr -d " ")" "$(grep ' src/main.rs$' target/.layr-times | cut -d' ' -f3)"

# 9g. A named save chooses its cache folders once, when it records their receipts: a folder that changes later (here
# during its pause) keeps the part it had, which its receipt describes. The edit waits for the end of the preparation.
paused_save() { # paused_save <out> <message>: a named save that pauses after its preparation, in the background
    LAYR_TRACE=1 LAYR_TEST_SAVE_PAUSE_MS=3000 l save -m "$2" > "$1" 2>&1 &
    pid=$!
    for _ in $(seq 400); do grep -q "prepared named save ready" "$1" && return 0; sleep 0.05; done
    return 1
}
part_of_target() { l overlay list 2>/dev/null | awk '$1 ~ /^target\./ { print $NF }'; }
cd $R/main
l line new rlate main >/dev/null
cd $R/rlate
l save --overlays --folder target -q
cp target/.layr-times $T/late-receipt
before=$(part_of_target)
echo late > late.txt; l add late.txt
paused_save $T/late.out late; eq "the save pauses after its preparation" 0 "$?"
echo built > target/late-output
wait $pid
eq "the named save succeeds" 0 "$?"
ok "the folder keeps its receipt" cmp -s $T/late-receipt target/.layr-times
eq "the line keeps its part" "$before" "$(part_of_target)"

# 9h. A folder without output at the preparation that gets its first output during the pause is due but has no
# receipt: its capture is not saved. APFS captures the folder before the pause, so it saves the empty folder.
if [ "$(uname -s)" != Darwin ]; then
    cd $R/main
    l line new rfirst main >/dev/null
    cd $R/rfirst
    clear_cache_output target; l save --overlays --folder target -q
    before=$(part_of_target)
    echo 'fn main() { println!("ten") }' > src/main.rs; l add src/main.rs
    touch target/gone && rm target/gone # the folder changed since its part, and holds no output
    paused_save $T/first.out first; eq "the save pauses after its preparation" 0 "$?"
    no "the empty folder has no receipt" test -e target/.layr-times
    echo built > target/first-output
    wait $pid
    eq "the named save succeeds" 0 "$?"
    has "it does not save the output without a receipt" "cache target of line rfirst got output after its source times were recorded" "$(cat $T/first.out)"
    eq "the line keeps its part" "$before" "$(part_of_target)"
fi

# 10. A kept folder with output whose tool compares no source by time (npm's node_modules: it compares package.json
# and its lockfile by content) leaves the older times on: a fast-forward that takes target gives the changed source
# the time its cache saw, and the next build compiles nothing. A kept pnpm folder (pnpm 10 and 11 skip a manifest
# older than their workspace state) leaves only newer times to the files its workspace state names, and to all files
# without a state that names them.
mkdir -p $T/nc/src
printf '[package]\nname = "r"\nversion = "0.1.0"\nedition = "2021"\n' > $T/nc/Cargo.toml
echo 'fn main() { println!("r") }' > $T/nc/src/main.rs
echo '{"name":"r","version":"1.0.0"}' > $T/nc/package.json
echo '{"name":"r","lockfileVersion":3,"packages":{"":{"name":"r","version":"1.0.0"}}}' > $T/nc/package-lock.json
printf 'target/\nCargo.lock\nnode_modules/\n' > $T/nc/.gitignore
printf 'target regenerable\nnode_modules regenerable\n' > $T/nc/.layrattributes
l init nc --from $T/nc -q >/dev/null
RL=$LAYR_ROOT/projects/nc/lines
cd $RL/main
l protect main --remove >/dev/null 2>&1 || true
# ff <line> [<command>]: a line from main that runs the command, changes the source, builds and saves its caches;
# main merges it into $out, after $before (the time of a file written then, in ns).
ff() {
    l line new $1 main >/dev/null
    cd $RL/$1
    eval "${2:-true}" || exit 1
    echo "fn main() { println!(\"$1\") }" > src/main.rs; l save -a -m "$1 work" -q
    cargo build --offline -q 2>/dev/null && l save --overlays -q || exit 1
    cd $RL/main
    touch $T/before && before=$(mtime $T/before) || exit 1
    out=$(l merge $1 2>&1)
}
mtime() { python3 -c 'import os, sys; print(os.stat(sys.argv[1]).st_mtime_ns)' "$1"; }
# A kept install whose reader is gated retains merge times. An admitted reader lets Cargo reuse its source times.
check_reader_times() { # <program> <donor line>
    local program=$1 donor=$2 build rc
    if [[ "$out" == *"source times: node_modules: Timed $program "* ]]; then
        ok "a refused $program reader keeps the merge time on the source" test "$(mtime src/main.rs)" -ge "$before"
        eq "the next build sees the source" "$donor" "$(cargo run --offline -q 2>/dev/null)"
    else
        eq "the source has the time that the cache saw" "$(mtime "$RL/$donor/src/main.rs")" "$(mtime src/main.rs)"
        ok "which is older than the merge" test "$(mtime src/main.rs)" -lt "$before"
        build=$(cargo build --offline 2>&1); rc=$?
        eq "the next build succeeds and compiles nothing" "0 0" "$rc $(printf '%s\n' "$build" | grep -c Compiling)"
    fi
}

cargo build --offline -q 2>/dev/null || exit 1
mkdir -p node_modules && echo main > node_modules/marker
l save --overlays -q
ff rt
has "main takes the cargo cache" "Took cache target" "$out"
eq "node_modules keeps main's output" main "$(cat node_modules/marker)"
if [ "${LAYR_TEST_NPM_TIMED:-}" = admit ]; then
    no "the canary's npm timed reader is admitted" grep -q 'source times: node_modules:' <<<"$out"
fi
check_reader_times npm rt
no "a merge that changes no install input names no install" grep -q "install required" <<<"$out"
rm package-lock.json && echo "lockfileVersion: '9.0'" > pnpm-lock.yaml && l add pnpm-lock.yaml && l save -a -m "pnpm" -q ||
    exit 1
ff rt2
has "main takes the next cargo cache" "Took cache target" "$out"
eq "node_modules still keeps main's output" main "$(cat node_modules/marker)"
ok "with pnpm's node_modules without a state the source keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"
eq "the next build sees the source" rt2 "$(cargo run --offline -q 2>/dev/null)"
# A workspace state of pnpm 12.15 or later (it has `validation`) that names the project, read by a pnpm in the range:
# its package.json keeps the newer time, the source gets the cache's.
state='{"projects":{"'$RL/main'":{}},"pnpmfiles":[],"validation":{}}'
echo "$state" > node_modules/.pnpm-workspace-state-v1.json && l save --overlays -q || exit 1
ff rt4 "echo '{\"name\":\"r\",\"version\":\"1.0.1\"}' > package.json"
has "main takes the cargo cache past pnpm's folder" "Took cache target" "$out"
eq "pnpm's folder keeps its state" "$state" "$(cat node_modules/.pnpm-workspace-state-v1.json)"
check_reader_times pnpm rt4
ok "the merged package.json keeps the merge's time" test "$(mtime package.json)" -ge "$before"
ok "which the cache saw older" test "$(mtime $RL/rt4/package.json)" -lt "$before"
# #10: the folder kept its own install while package.json changed: the merge names it, doctor keeps it.
has "a kept install whose package.json changed is named" "node_modules: install required: package.json changed" "$out"
has "doctor keeps the install that a merge left behind" "recipe.install-required" "$(l doctor --json)"
# A state of a pnpm that names no pnpmfiles (only whether one exists): it cannot say which, so only newer times.
l save --overlays -q && echo '{"projects":{"'$RL/main'":{}},"pnpmfileExists":true}' > node_modules/.pnpm-workspace-state-v1.json ||
    exit 1
ff rt5
has "main takes the cargo cache again" "Took cache target" "$out"
ok "with pnpmfiles unknown the source keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"
# The state's bytes are the writer's evidence: a field that the tested pnpm does not write.
if [[ "$out" != *"source times: node_modules: Timed pnpm "* ]]; then
    has "a state with a field that pnpm in the range does not write is refused" "node.state-malformed" "$(l doctor --json)"
fi
# A merge that moves the project back to npm leaves pnpm's workspace state in the kept folder: pnpm may still read it.
l save --overlays -q && echo '{}' > node_modules/.pnpm-workspace-state-v1.json || exit 1
ff rt3 "rm pnpm-lock.yaml && cp $T/nc/package-lock.json . && l add package-lock.json"
has "main takes the cargo cache of the npm line" "Took cache target" "$out"
ok "main has npm's lockfile" test -f package-lock.json -a ! -e pnpm-lock.yaml
ok "with pnpm's state left the source keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"
has "a merge that removes the lockfile that detected the folder names the kept install" "node_modules: install required" "$out"
# #10 for a merge by state id: the same check, with no line to take caches from.
l line new rt11 main >/dev/null && cd $RL/rt11 && echo '{"name":"r","version":"1.0.3"}' > package.json && l save -a -m rt11 -q || exit 1
sid=$(l rev-parse head) && cd $RL/main || exit 1
out=$(l merge "$sid" 2>&1)
has "a merge by state id names the kept install" "node_modules: install required: package.json changed" "$out"
# A merge that applies nothing names no install, also with an unsaved edit of package.json.
saved=$(cat package.json) && echo '{"name":"r","version":"1.0.4"}' > package.json || exit 1
out=$(l merge "$sid" 2>&1)
no "a merge that applies nothing names no install" grep -q "install required" <<<"$out"
echo "$saved" > package.json

# 11. A kept folder without an adapter (dist/, with output that no save has) vetoes older times, and the merge names
# it. Its overlay can declare which files its tool compares by time (`timed-files`; [] = none).
# Only dist controls source timing here. The synthetic node_modules names no timed files.
rm node_modules/.pnpm-workspace-state-v1.json || exit 1
l config "overlay.$(overlay node_modules).timed-files" '[]' >/dev/null || exit 1
printf 'target regenerable\nnode_modules regenerable\ndist regenerable\n' > .layrattributes
printf 'target/\nCargo.lock\nnode_modules/\ndist/\n' > .gitignore
l add .layrattributes .gitignore && l save -m "dist" -q && mkdir -p dist && echo main > dist/out && l save --overlays -q || exit 1
echo rt6 > dist/out
ff rt6
has "main takes the cargo cache past dist" "Took cache target" "$out"
has "the merge names the folder that vetoes older times" "source times: dist: it kept its output" "$out"
ok "the source keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"
l config "overlay.$(overlay dist).timed-files" '[]' >/dev/null && echo rt7 > dist/out || exit 1
ff rt7
has "main takes the cargo cache again" "Took cache target" "$out"
no "with timed-files [] nothing vetoes" grep -q "source times: dist" <<<"$out"
eq "the source has the time that the cache saw" "$(mtime $RL/rt7/src/main.rs)" "$(mtime src/main.rs)"
l config "overlay.$(overlay dist).timed-files" '["src/main.rs"]' >/dev/null && echo rt8 > dist/out || exit 1
ff rt8
ok "a declared file keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"
l config "overlay.$(overlay dist).timed-files" '["../x"]' >/dev/null && echo rt9 > dist/out || exit 1
ff rt9
has "a path out of the line vetoes, with the reason" "timed-files names \"../x\", no path in the line" "$out"

# 12. The overlay that supplies a kept folder's output names its adapter: in a view whose node_modules overlay names
# cargo (which names no timed files), the kept node_modules vetoes, although main's npm overlay names none.
l config "overlay.$(overlay dist).timed-files" '[]' >/dev/null || exit 1
l overlay create nv -q && l overlay use nv -q || exit 1
echo view > node_modules/marker && echo view > dist/out && l save --overlays -q || exit 1
NV=$(overlay node_modules).view.nv
has "the view has its own node_modules cache" "$NV" "$(l overlay list)"
l overlay set "$NV" --prune cargo >/dev/null || exit 1
echo own > node_modules/marker
ff rt10
has "main takes the cargo cache in the view" "Took cache target" "$out"
has "the view's node_modules vetoes older times" "source times: node_modules:" "$out"
ok "the source keeps the merge's time" test "$(mtime src/main.rs)" -ge "$before"

finish
