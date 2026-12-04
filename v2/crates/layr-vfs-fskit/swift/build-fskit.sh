#!/bin/zsh
# Build liblayr_vfs_fskit.a and compile/verify the Swift macOS FSKit shim (`LayrFS2Shim.swift`).
#
# Uses an isolated build directory + DerivedData path and an EXIT trap that unregisters any
# generated .app/.appex inside the build output directory from LaunchServices — NEVER touching
# /Users/igor/Applications/Layr.app.
#
# Usage:
#   ./swift/build-fskit.sh                 # debug staticlib + Swift compile & symbol verify
#   PROFILE=release ./swift/build-fskit.sh # release staticlib + Swift compile & symbol verify
set -euo pipefail

SCRIPT_DIR=${0:A:h}
CRATE_DIR=${SCRIPT_DIR:h}
WORKSPACE_DIR=${CRATE_DIR:h:h}

PROFILE=${PROFILE:-debug}
ARCH=${ARCH:-$(uname -m)}
MACOS_TARGET=${MACOS_TARGET:-27.0}
TARGET_DIR=${CARGO_TARGET_DIR:-"$WORKSPACE_DIR/target"}
BUILD_DIR=${BUILD_DIR:-"$TARGET_DIR/fskit-build"}
DERIVED_DATA="$BUILD_DIR/DerivedData"
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

unregister_build_bundles() {
    # Unregister ONLY temporary build-folder bundles under $BUILD_DIR so LaunchServices
    # can never shadow the installed /Users/igor/Applications/Layr.app.
    [ -d "$BUILD_DIR" ] || return 0
    [ -x "$LSREGISTER" ] || return 0
    local bundle
    while IFS= read -r -d '' bundle; do
        case "$bundle" in
            /Users/igor/Applications/*|/Applications/*) continue ;;
        esac
        "$LSREGISTER" -u "$bundle" >/dev/null 2>&1 || true
    done < <(find "$BUILD_DIR" \( -name '*.appex' -o -name '*.app' \) -print0 2>/dev/null)
}
trap unregister_build_bundles EXIT

mkdir -p "$BUILD_DIR" "$DERIVED_DATA"

echo "[1/3] Building Rust staticlib layr-vfs-fskit ($PROFILE)..."
CARGO_ARGS=(-p layr-vfs-fskit)
if [ "$PROFILE" = "release" ]; then
    CARGO_ARGS+=(--release)
fi
(cd "$WORKSPACE_DIR" && cargo build "${CARGO_ARGS[@]}")

STATICLIB="$TARGET_DIR/$PROFILE/liblayr_vfs_fskit.a"
if [ ! -f "$STATICLIB" ]; then
    echo "error: expected staticlib not found at $STATICLIB" >&2
    exit 1
fi

SDK=$(xcrun --show-sdk-path)
HEADER="$CRATE_DIR/include/layr_vfs_fskit.h"
SHIM_SWIFT="$SCRIPT_DIR/LayrFS2Shim.swift"
SHIM_OBJ="$BUILD_DIR/LayrFS2Shim.o"

echo "[2/3] Compiling Swift FSKit shim against SDK ($SDK, target=${ARCH}-apple-macosx${MACOS_TARGET})..."
swiftc -c \
    -warnings-as-errors \
    -sdk "$SDK" \
    -target "${ARCH}-apple-macosx${MACOS_TARGET}" \
    -import-objc-header "$HEADER" \
    "$SHIM_SWIFT" \
    -o "$SHIM_OBJ"

if [ -n "${XCODE_PROJECT:-}" ] && [ -d "${XCODE_PROJECT}" ]; then
    echo "[xcode] Building ${XCODE_PROJECT} with isolated -derivedDataPath $DERIVED_DATA..."
    xcodebuild \
        -project "$XCODE_PROJECT" \
        -scheme "${XCODE_SCHEME:-LayrFS2}" \
        -configuration "${XCODE_CONFIGURATION:-Release}" \
        -derivedDataPath "$DERIVED_DATA" \
        CODE_SIGNING_ALLOWED=NO \
        build
fi

echo "[3/3] Verifying every _layr_vfs_* symbol referenced by Swift is exported by liblayr_vfs_fskit.a..."
EXPORTED=$((nm -gU "$STATICLIB" 2>/dev/null || true) | awk '{print $NF}' | grep '^_layr_vfs_' | sort -u)
REFERENCED=$((nm -u "$SHIM_OBJ" 2>/dev/null || true) | awk '{print $NF}' | grep '^_layr_vfs_' | sort -u)

MISSING=0
while IFS= read -r sym; do
    [ -z "$sym" ] && continue
    if ! printf '%s\n' "$EXPORTED" | grep -qx "$sym"; then
        echo "error: unresolved C ABI symbol in staticlib: $sym" >&2
        MISSING=1
    fi
done <<< "$REFERENCED"

if [ "$MISSING" -ne 0 ]; then
    exit 1
fi

REF_COUNT=$(printf '%s\n' "$REFERENCED" | grep -c '^_layr_vfs_' || true)
EXP_COUNT=$(printf '%s\n' "$EXPORTED" | grep -c '^_layr_vfs_' || true)
echo "OK: $STATICLIB ($EXP_COUNT exported layr_vfs_* symbols), $SHIM_OBJ ($REF_COUNT referenced layr_vfs_* symbols verified)."
