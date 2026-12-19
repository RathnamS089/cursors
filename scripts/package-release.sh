#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

ARCH="$(uname -m)"
case "$ARCH" in
  arm64|aarch64) ARCH_LABEL="arm64" ;;
  x86_64)        ARCH_LABEL="x64" ;;
  *)             ARCH_LABEL="$ARCH" ;;
esac

CARGO_BIN="${CARGO:-$HOME/.cargo/bin/cargo}"
if [ ! -x "$CARGO_BIN" ]; then
  CARGO_BIN="$(command -v cargo)"
fi

echo "==> Building macOS release ($ARCH_LABEL)..."
make CARGO="$CARGO_BIN" app SIGN_ID="${SIGN_ID:--}"
make CARGO="$CARGO_BIN" selftest SIGN_ID="${SIGN_ID:--}"
"$CARGO_BIN" test --release

DIST_DIR="$ROOT/dist"
STAGE_DIR="$DIST_DIR/stage-macos-$ARCH_LABEL"
rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR/extensions"

cp -R "$ROOT/build/Halo.app" "$STAGE_DIR/Halo.app"
cp -R "$ROOT/extensions/halo-editor-bridge" "$STAGE_DIR/extensions/halo-editor-bridge"
cp "$ROOT/README.md" "$STAGE_DIR/README.md"

OUT_ZIP="$DIST_DIR/Halo-macos-$ARCH_LABEL.zip"
rm -f "$OUT_ZIP" "$OUT_ZIP.sha256"
ditto -c -k --sequesterRsrc "$STAGE_DIR" "$OUT_ZIP"
(cd "$DIST_DIR" && shasum -a 256 "$(basename "$OUT_ZIP")" > "$(basename "$OUT_ZIP").sha256")
rm -rf "$STAGE_DIR"

echo "==> Packaged: $OUT_ZIP"
cat "$OUT_ZIP.sha256"
