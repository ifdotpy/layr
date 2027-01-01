#!/bin/zsh
# Build liblayr_vfs_fskit.a, compile/verify the Swift macOS FSKit shim (`LayrFS2Shim.swift`),
# and optionally package the standalone macOS 27 `Layr2.app` + `LayrFS2.appex` bundle.
#
# Uses an isolated DerivedData path (/tmp/layr2-fskit-dd by default, NEVER inside the repo)
# and an EXIT trap that unregisters any generated .app/.appex inside the build output from
# LaunchServices — NEVER touching /Users/igor/Applications/Layr.app or v1 LayrFS.
#
# Usage:
#   ./swift/build-fskit.sh                               # debug staticlib + Swift compile & symbol verify
#   PROFILE=release ./swift/build-fskit.sh               # release staticlib + Swift compile & symbol verify
#   PACKAGE_APP=1 ./swift/build-fskit.sh                 # also generate Xcode project & build unsigned Layr2.app
#   PACKAGE_APP=1 DEVELOPMENT_TEAM=XYZ ./swift/build-fskit.sh  # signed Layr2.app build
set -euo pipefail

SCRIPT_DIR=${0:A:h}
CRATE_DIR=${SCRIPT_DIR:h}
WORKSPACE_DIR=${CRATE_DIR:h:h}
MACOS_DIR="$CRATE_DIR/macos"

PROFILE=${PROFILE:-debug}
ARCH=${ARCH:-$(uname -m)}
MACOS_TARGET=${MACOS_TARGET:-27.0}
PACKAGE_APP=${PACKAGE_APP:-0}
XCODE_CONFIGURATION=${XCODE_CONFIGURATION:-$([ "$PROFILE" = "release" ] && echo Release || echo Debug)}
TARGET_DIR=${CARGO_TARGET_DIR:-"$WORKSPACE_DIR/target"}
BUILD_DIR=${BUILD_DIR:-"$TARGET_DIR/fskit-build"}
DERIVED_DATA=${DERIVED_DATA:-/tmp/layr2-fskit-dd}
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister

# Ensure Xcode (not CommandLineTools) is active when available so xcodebuild & FSKit SDK work.
if [ -z "${DEVELOPER_DIR:-}" ]; then
    if ! xcodebuild -version >/dev/null 2>&1; then
        if [ -d "/Applications/Xcode.app/Contents/Developer" ]; then
            export DEVELOPER_DIR="/Applications/Xcode.app/Contents/Developer"
        fi
    fi
fi

# Safety guard: DerivedData must never live inside the repo or Applications directories.
case "${DERIVED_DATA:A}" in
    "${WORKSPACE_DIR:A}"*|"${CRATE_DIR:A}"*|/Users/igor/Applications*|/Applications*)
        echo "error: DERIVED_DATA ($DERIVED_DATA) must be outside the repository and Applications folders" >&2
        exit 1
        ;;
esac

unregister_dir_bundles() {
    local dir="$1"
    [ -d "$dir" ] || return 0
    [ -x "$LSREGISTER" ] || return 0
    local bundle
    while IFS= read -r -d '' bundle; do
        case "$bundle" in
            /Users/igor/Applications/*|/Applications/*) continue ;;
        esac
        "$LSREGISTER" -u "$bundle" >/dev/null 2>&1 || true
    done < <(find "$dir" \( -name '*.appex' -o -name '*.app' \) -print0 2>/dev/null)
}

unregister_build_bundles() {
    # Unregister ONLY temporary build-folder bundles under $DERIVED_DATA and $BUILD_DIR so
    # LaunchServices can never shadow the installed /Users/igor/Applications/Layr.app.
    unregister_dir_bundles "$DERIVED_DATA"
    unregister_dir_bundles "$BUILD_DIR"
}
trap unregister_build_bundles EXIT

mkdir -p "$BUILD_DIR" "$DERIVED_DATA"

TOTAL_STEPS=$([ "$PACKAGE_APP" = "1" ] && echo 4 || echo 3)

echo "[1/${TOTAL_STEPS}] Building Rust staticlib layr-vfs-fskit ($PROFILE, target_dir=$TARGET_DIR)..."
CARGO_ARGS=(-p layr-vfs-fskit --crate-type staticlib)
if [ "$PROFILE" = "release" ]; then
    CARGO_ARGS+=(--release)
fi
(cd "$WORKSPACE_DIR" && MACOSX_DEPLOYMENT_TARGET="$MACOS_TARGET" CARGO_TARGET_DIR="$TARGET_DIR" cargo rustc "${CARGO_ARGS[@]}")

STATICLIB="$TARGET_DIR/$PROFILE/liblayr_vfs_fskit.a"
if [ ! -f "$STATICLIB" ]; then
    echo "error: expected staticlib not found at $STATICLIB" >&2
    exit 1
fi

SDK=$(xcrun --sdk macosx --show-sdk-path)
HEADER="$CRATE_DIR/include/layr_vfs_fskit.h"
SHIM_SWIFT="$SCRIPT_DIR/LayrFS2Shim.swift"
SHIM_OBJ="$BUILD_DIR/LayrFS2Shim.o"

echo "[2/${TOTAL_STEPS}] Compiling Swift FSKit shim against SDK ($SDK, target=${ARCH}-apple-macosx${MACOS_TARGET})..."
xcrun swiftc -c \
    -warnings-as-errors \
    -sdk "$SDK" \
    -target "${ARCH}-apple-macosx${MACOS_TARGET}" \
    -import-objc-header "$HEADER" \
    "$SHIM_SWIFT" \
    -o "$SHIM_OBJ"

echo "[3/${TOTAL_STEPS}] Verifying every _layr_vfs_* symbol referenced by Swift is exported by liblayr_vfs_fskit.a..."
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

if [ "$PACKAGE_APP" = "1" ]; then
    echo "[4/${TOTAL_STEPS}] Generating Xcode project & building Layr2.app + LayrFS2.appex in $DERIVED_DATA..."
    if ! command -v xcodegen >/dev/null 2>&1; then
        echo "error: xcodegen is required when PACKAGE_APP=1" >&2
        exit 1
    fi

    xcodegen generate --spec "$MACOS_DIR/project.yml" --project "$MACOS_DIR"

    XCODE_ARGS=(
        -project "$MACOS_DIR/LayrFS2Host.xcodeproj"
        -scheme LayrFS2Host
        -configuration "$XCODE_CONFIGURATION"
        -derivedDataPath "$DERIVED_DATA"
        "ARCHS=$ARCH"
        "LAYR_VFS_LIB_DIR=$TARGET_DIR/$PROFILE"
    )
    if [ -n "${DEVELOPMENT_TEAM:-}" ]; then
        XCODE_ARGS+=("DEVELOPMENT_TEAM=$DEVELOPMENT_TEAM")
    else
        XCODE_ARGS+=(CODE_SIGNING_ALLOWED=NO)
    fi

    xcodebuild "${XCODE_ARGS[@]}" build

    APP_BUNDLE="$DERIVED_DATA/Build/Products/$XCODE_CONFIGURATION/Layr2.app"
    APPEX_BUNDLE="$APP_BUNDLE/Contents/Extensions/LayrFS2.appex"
    APPEX_BIN="$APPEX_BUNDLE/Contents/MacOS/LayrFS2"
    APP_PLIST="$APP_BUNDLE/Contents/Info.plist"
    APPEX_PLIST="$APPEX_BUNDLE/Contents/Info.plist"

    if [ ! -x "$APPEX_BIN" ]; then
        echo "error: expected LayrFS2 extension binary not found at $APPEX_BIN" >&2
        exit 1
    fi

    APP_BID=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APP_PLIST")
    APPEX_BID=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$APPEX_PLIST")
    SHORT_NAME=$(/usr/libexec/PlistBuddy -c 'Print :EXAppExtensionAttributes:FSShortName' "$APPEX_PLIST")
    FS_NAME=$(/usr/libexec/PlistBuddy -c 'Print :EXAppExtensionAttributes:FSPersonalities:LayrFS2Personality:FSName' "$APPEX_PLIST")
    EXT_POINT=$(/usr/libexec/PlistBuddy -c 'Print :EXAppExtensionAttributes:EXExtensionPointIdentifier' "$APPEX_PLIST")

    if [ "$APP_BID" != "dev.layr.fshost2" ]; then
        echo "error: unexpected host CFBundleIdentifier: $APP_BID (expected dev.layr.fshost2)" >&2
        exit 1
    fi
    if [ "$APPEX_BID" != "dev.layr.fshost2.fs" ]; then
        echo "error: unexpected extension CFBundleIdentifier: $APPEX_BID (expected dev.layr.fshost2.fs)" >&2
        exit 1
    fi
    if [ "$SHORT_NAME" != "layrfs" ]; then
        echo "error: unexpected FSShortName: $SHORT_NAME (expected layrfs)" >&2
        exit 1
    fi
    if [ "$FS_NAME" != "LayrFS2" ]; then
        echo "error: unexpected FSName: $FS_NAME (expected LayrFS2)" >&2
        exit 1
    fi
    if [ "$EXT_POINT" != "com.apple.fskit.fsmodule" ]; then
        echo "error: unexpected EXExtensionPointIdentifier: $EXT_POINT" >&2
        exit 1
    fi

    UNDEF_VFS=$((nm -u "$APPEX_BIN" 2>/dev/null || true) | awk '{print $NF}' | grep '^_layr_vfs_' || true)
    if [ -n "$UNDEF_VFS" ]; then
        echo "error: LayrFS2 binary has undefined _layr_vfs_* symbols:" >&2
        echo "$UNDEF_VFS" >&2
        exit 1
    fi

    LINKED_VFS=$(((nm "$APPEX_BIN" 2>/dev/null || true) | awk '{print $NF}' | grep '^_layr_vfs_' || true) | sort -u | wc -l | tr -d ' ')
    if [ "${LINKED_VFS:-0}" -eq 0 ]; then
        echo "error: LayrFS2 binary contains 0 linked _layr_vfs_* symbols" >&2
        exit 1
    fi

    echo "OK: Built $APP_BUNDLE"
    echo "    Host Bundle ID:      $APP_BID"
    echo "    Extension Bundle ID: $APPEX_BID"
    echo "    FSShortName / Name:  $SHORT_NAME / $FS_NAME ($EXT_POINT)"
    echo "    Extension Binary:    $APPEX_BIN ($LINKED_VFS linked _layr_vfs_* symbols, 0 undefined)"
fi
