#!/bin/bash
# ci: macos
# Cross-location reuse in this fixture is explicitly opted in with cache-portable/cache.portable.
# A cache is on disk once (docs/cache-overlays.md, "One copy on disk"). A cache state whose native copy gc retired
# lives as hot blobs of the overlay's object store. A tree that layr builds from those objects (the state again, or
# the cache folder of a new line) clones each hot blob: it shares the blocks of the blob and takes no new space.
. "$(dirname "$0")/lib.sh"
[ "$(uname -s)" = Darwin ] || { echo "$(basename "$0") (APFS only): 0 passed, 0 failed"; exit 0; }

# The bytes of `file` that no other file shares (APFS ATTR_CMNEXT_PRIVATESIZE).
private_bytes() {
    python3 - "$1" <<'EOF'
import ctypes, struct, sys
libc = ctypes.CDLL(None)
class AttrList(ctypes.Structure):
    _fields_ = [("count", ctypes.c_ushort), ("reserved", ctypes.c_ushort), ("common", ctypes.c_uint),
                ("vol", ctypes.c_uint), ("dir", ctypes.c_uint), ("file", ctypes.c_uint), ("fork", ctypes.c_uint)]
attrs = AttrList(5, 0, 0x80000000, 0, 0, 0, 0x8)  # ATTR_CMN_RETURNED_ATTRS, ATTR_CMNEXT_PRIVATESIZE
buf = ctypes.create_string_buffer(32)
# FSOPT_NOFOLLOW | FSOPT_PACK_INVAL_ATTRS | FSOPT_ATTR_CMN_EXTENDED
if libc.getattrlist(sys.argv[1].encode(), ctypes.byref(attrs), buf, 32, 0x1 | 0x8 | 0x20) != 0:
    sys.exit("getattrlist failed")
print(struct.unpack_from("<Q", buf.raw, 24)[0])
EOF
}

sample "$T/src"
echo 'target regenerable cache-portable' > "$T/src/.layrattributes"
echo '/target' >> "$T/src/.gitignore"
l init p --from "$T/src" -q >/dev/null
P=$LAYR_ROOT/projects/p/lines
O=$LAYR_ROOT/projects/p/meta/overlays/$TG
cd "$P/main" || exit 1
l protect main --remove >/dev/null 2>&1 || true
l migrate >/dev/null 2>&1
eq "the project keeps its states as objects" "true" "$(l config objects.enabled 2>/dev/null | tr -d '"' | tail -1)"
mkdir -p target/debug
head -c 8000000 /dev/urandom > target/debug/big.bin
echo small > target/debug/small.txt
echo a >> notes.txt
ok "a named save saves the cache" l save -qam "first build"
# Right after the save, before gc or a new line: the save cloned the new blob from the file of the sealed state
# (fclonefileat), so the blob shares the state file's blocks and the state file keeps its seal.
blob=$(find "$O/meta/objects/blobs" -type f -size +7000k 2>/dev/null | head -1)
ok "the object store holds the large file as a hot blob" test -n "$blob"
sync; sleep 1
eq "the fresh blob shares all its blocks (private bytes)" 0 "$(private_bytes "$blob")"
eq "the blob has the bytes of the build" "$(shasum < target/debug/big.bin)" "$(shasum < "$blob")"
no "doctor names no copy of the save" grep -q 'storage\.' <<<"$(l doctor --json)"
l gc -q >/dev/null 2>&1
sync; sleep 1

# A new line builds the cache folder from the objects when the native copy is gone, else clones the copy.
l line new w >/dev/null 2>&1
cd "$P/w" || exit 1
eq "the new line gets the cache" "$(shasum < "$P/main/target/debug/big.bin")" "$(shasum < target/debug/big.bin)"
eq "the small file comes too" small "$(cat target/debug/small.txt)"
sync; sleep 1
eq "the large file of the new line shares all its blocks (private bytes)" 0 "$(private_bytes target/debug/big.bin)"

eq "the hot blob shares its blocks with the line" 0 "$(private_bytes "$blob")"

# A hot blob whose bytes changed is no source: the check on the new file fails, the line starts without that cache,
# and no temporary file stays.
chmod u+w "$blob"
printf 'X' | dd of="$blob" bs=1 seek=100 conv=notrunc 2>/dev/null
out=$(l line new w2 2>&1)
echo "info: line new with a changed blob: $out" >&2
no "the changed bytes do not reach the new line" cmp -s "$blob" "$P/w2/target/debug/big.bin"
eq "no temporary file of the clone stays" "" "$(find "$P/w2" "$O" -name '.layr-write-*' 2>/dev/null)"

# A staging folder that a stopped command left goes at the next gc; one that a live process holds stays.
mkdir -p "$O/states/.layr-apfs-held-gone/tree" "$O/states/.layr-apfs-held-live/tree"
head -c 100000 /dev/urandom > "$O/states/.layr-apfs-held-gone/tree/partial.bin"
python3 -c 'import fcntl, os, sys, time; fd = os.open(sys.argv[1], os.O_RDONLY); fcntl.flock(fd, fcntl.LOCK_EX); time.sleep(60)' \
    "$O/states/.layr-apfs-held-live" &
holder=$!
sleep 1
touch -t 202001010000 "$O/states/.layr-apfs-held-gone" "$O/states/.layr-apfs-held-live"
out=$(l gc -n 2>&1)
has "gc -n lists the stale staging folder" "would remove 1 staging folder(s) of stopped commands" "$out"
ok "gc -n keeps it" test -d "$O/states/.layr-apfs-held-gone"
out=$(cd "$P/main" && l gc 2>&1)
has "gc removes the stale staging folder" "removed 1 staging folder(s) of stopped commands" "$out"
no "the stale staging folder is gone" test -e "$O/states/.layr-apfs-held-gone"
ok "the folder that a live process holds stays" test -d "$O/states/.layr-apfs-held-live"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null
rm -rf "$O/states/.layr-apfs-held-live"

# The state tree built again from the objects (a push reads it so) shares the blocks of the blobs too.
states=$(find "$O/states" -mindepth 1 -maxdepth 1 -type d -name '01*' | wc -l | tr -d ' ')
echo "info: native cache state folders after gc and line new: $states" >&2
for d in "$O"/states/01*; do
    [ -f "$d/debug/big.bin" ] || continue
    eq "a cache state built from the objects shares the blob's blocks ($(basename "$d"))" 0 "$(private_bytes "$d/debug/big.bin")"
done

finish
