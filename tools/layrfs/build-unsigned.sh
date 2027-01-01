#!/bin/zsh
# Unsigned Release build; prints diagnostics only.
D=${0:A:h}
REPO_DIR="$D/../.."
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
(cd "$REPO_DIR" && CARGO_TARGET_DIR="$TARGET_DIR" cargo rustc --release -p layr-vfs-fskit --crate-type staticlib) || exit $?
cd $D && xcodebuild -project LayrFSHost.xcodeproj -scheme LayrFSHost -configuration Release -derivedDataPath $D/build CODE_SIGNING_ALLOWED=NO LAYR_VFS2_LIB_DIR="$TARGET_DIR/release" build "$@" > $D/build-unsigned.log 2>&1
rc=$?
grep -E "^/.*(error|warning):" $D/build-unsigned.log | sed "s|$D/||" | sort -u
echo "exit=$rc"; tail -2 $D/build-unsigned.log
