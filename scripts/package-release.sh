#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

HOST_ARCH="$(uname -m)"
REQ_ARCH="${1:-$HOST_ARCH}"
case "$REQ_ARCH" in
  arm64|aarch64)
    ARCH_LABEL="arm64"
    CLANG_ARCH="arm64"
    RUST_TARGET="aarch64-apple-darwin"
    ;;
  x86_64|x64|amd64)
    ARCH_LABEL="x64"
    CLANG_ARCH="x86_64"
    RUST_TARGET="x86_64-apple-darwin"
    ;;
  *)
    echo "Unsupported macOS arch: $REQ_ARCH (expected arm64 or x64)" >&2
    exit 1
    ;;
esac

CARGO_BIN="${CARGO:-$HOME/.cargo/bin/cargo}"
if [ ! -x "$CARGO_BIN" ]; then
  CARGO_BIN="$(command -v cargo)"
fi

SIGN_ID_EFF="${SIGN_ID:--}"
BUILD_APP="$ROOT/build/macos-$ARCH_LABEL/Halo.app"
CORE_LIB="$ROOT/target/$RUST_TARGET/release/libfixcore.a"
FRAMEWORKS="-framework Cocoa -framework QuartzCore -framework Speech -framework AVFoundation -framework Carbon"

echo "==> Building macOS release ($ARCH_LABEL / $RUST_TARGET)..."
"$CARGO_BIN" build --release --target "$RUST_TARGET"

rm -rf "$BUILD_APP"
mkdir -p "$BUILD_APP/Contents/MacOS" "$BUILD_APP/Contents/Resources"
clang -arch "$CLANG_ARCH" -O2 -fobjc-arc -Wall -mmacosx-version-min=14.0 \
  shell/trio.m "$CORE_LIB" $FRAMEWORKS -o "$BUILD_APP/Contents/MacOS/Halo"
cp shell/Info.plist "$BUILD_APP/Contents/Info.plist"
[ ! -f shell/AppIcon.icns ] || cp shell/AppIcon.icns "$BUILD_APP/Contents/Resources/"
codesign --force --sign "$SIGN_ID_EFF" "$BUILD_APP"

echo "==> Verifying Mach-O architecture..."
lipo -archs "$BUILD_APP/Contents/MacOS/Halo"
lipo -archs "$BUILD_APP/Contents/MacOS/Halo" | grep -q "$CLANG_ARCH"

if [ "$CLANG_ARCH" = "$HOST_ARCH" ]; then
  "$BUILD_APP/Contents/MacOS/Halo" --self-test
  "$ROOT/target/$RUST_TARGET/release/halo" --self-test
  "$CARGO_BIN" test --release --target "$RUST_TARGET"
fi

DIST_DIR="$ROOT/dist"
STAGE_DIR="$DIST_DIR/stage-macos-$ARCH_LABEL"
rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR/extensions"

cp -R "$BUILD_APP" "$STAGE_DIR/Halo.app"
cp -R "$ROOT/extensions/halo-editor-bridge" "$STAGE_DIR/extensions/halo-editor-bridge"
cp "$ROOT/README.md" "$STAGE_DIR/README.md"

OUT_ZIP="$DIST_DIR/Halo-macos-$ARCH_LABEL.zip"
rm -f "$OUT_ZIP" "$OUT_ZIP.sha256"
ditto -c -k --sequesterRsrc "$STAGE_DIR" "$OUT_ZIP"
(cd "$DIST_DIR" && shasum -a 256 "$(basename "$OUT_ZIP")" > "$(basename "$OUT_ZIP").sha256")
rm -rf "$STAGE_DIR"

echo "==> Packaged: $OUT_ZIP"
cat "$OUT_ZIP.sha256"
