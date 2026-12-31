#!/usr/bin/env bash
# Build and package atlify-board.app + drag-to-Applications DMG + CLI tarball for M-series Macs (arm64).
# Usage:
#   ./scripts/bundle-macos.sh [version] [target]
# Example:
#   ./scripts/bundle-macos.sh 0.1.0 aarch64-apple-darwin
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

VER="${1:-$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)}"
TARGET="${2:-aarch64-apple-darwin}"
OUT_DIR="$ROOT_DIR/dist"
APP_BUNDLE="$OUT_DIR/atlify-board.app"
DMG_STAGING="$OUT_DIR/dmg"
DMG_PATH="$OUT_DIR/atlify-board-${VER}-macos-arm64.dmg"
TAR_STAGE="$OUT_DIR/atlify-board-${VER}-macos-arm64"
TAR_PATH="$OUT_DIR/atlify-board-${VER}-macos-arm64.tar.gz"

echo "==> Building atlify-board ${VER} for ${TARGET} (Apple Silicon)..."
cargo build --release --target "$TARGET" --bins

BIN_DIR="$ROOT_DIR/target/${TARGET}/release"
rm -rf "$APP_BUNDLE" "$DMG_STAGING" "$DMG_PATH" "$TAR_STAGE" "$TAR_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

# Main GUI executable + bundled CLI and headless daemon.
# Keep executable names distinct on case-insensitive APFS (`atlify-board-ui` != `atlify-board`).
cp "$BIN_DIR/atlify-board-ui" "$APP_BUNDLE/Contents/MacOS/atlify-board-ui"
cp "$BIN_DIR/atlify-board" "$APP_BUNDLE/Contents/MacOS/atlify-board"
cp "$BIN_DIR/atlify-board-daemon" "$APP_BUNDLE/Contents/MacOS/atlify-board-daemon"
chmod +x \
  "$APP_BUNDLE/Contents/MacOS/atlify-board-ui" \
  "$APP_BUNDLE/Contents/MacOS/atlify-board" \
  "$APP_BUNDLE/Contents/MacOS/atlify-board-daemon"

# Sanity-check that all 3 binaries are distinct arm64 Mach-O executables (and run --version on native arm64)
for bin_name in atlify-board-ui atlify-board atlify-board-daemon; do
  bin_path="$APP_BUNDLE/Contents/MacOS/${bin_name}"
  file "$bin_path" | grep -q "arm64"
done
if [ "$(uname -m)" = "arm64" ]; then
  "$APP_BUNDLE/Contents/MacOS/atlify-board-ui" --version | grep -q "^atlify-board-ui "
  "$APP_BUNDLE/Contents/MacOS/atlify-board" --version | grep -q "^atlify-board "
  "$APP_BUNDLE/Contents/MacOS/atlify-board-daemon" --version | grep -q "^atlify-board-daemon "
fi

# Compile macOS .icns icon from 1024x1024 source PNG
ICONSET="$OUT_DIR/atlify-board.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
for sz in 16 32 128 256 512; do
  sips -z "$sz" "$sz" "$ROOT_DIR/assets/atlify-board-icon.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
  sz2=$((sz * 2))
  sips -z "$sz2" "$sz2" "$ROOT_DIR/assets/atlify-board-icon.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP_BUNDLE/Contents/Resources/atlify-board.icns"
rm -rf "$ICONSET"

# Write valid XML Info.plist (<?xml must start at byte 0)
python3 - "$VER" <<'PY' > "$APP_BUNDLE/Contents/Info.plist"
import sys
ver = sys.argv[1]
plist = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>atlify-board</string>
  <key>CFBundleDisplayName</key><string>atlify-board</string>
  <key>CFBundleIdentifier</key><string>com.kongeskog.atlify-board</string>
  <key>CFBundleVersion</key><string>{ver}</string>
  <key>CFBundleShortVersionString</key><string>{ver}</string>
  <key>CFBundleExecutable</key><string>atlify-board-ui</string>
  <key>CFBundleIconFile</key><string>atlify-board</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>atlify-board uses your local network to discover and sync encrypted peer-to-peer boards with nearby devices over Iroh QUIC.</string>
</dict>
</plist>
"""
sys.stdout.write(plist)
PY
plutil -lint "$APP_BUNDLE/Contents/Info.plist"

# Ad-hoc sign bundle (required for Apple Silicon execution) and verify
codesign --force --deep --sign - "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

# Create drag-to-Applications DMG
mkdir -p "$DMG_STAGING"
cp -R "$APP_BUNDLE" "$DMG_STAGING/"
ln -s /Applications "$DMG_STAGING/Applications"
hdiutil create -volname "atlify-board ${VER}" \
  -srcfolder "$DMG_STAGING" \
  -ov -format UDZO \
  "$DMG_PATH"
rm -rf "$DMG_STAGING"

# Also package raw CLI + UI + daemon tarball for terminal / automation installs
mkdir -p "$TAR_STAGE"
cp "$BIN_DIR/atlify-board" "$BIN_DIR/atlify-board-ui" "$BIN_DIR/atlify-board-daemon" "$TAR_STAGE/"
cp "$ROOT_DIR/README.md" "$ROOT_DIR/LICENSE" "$TAR_STAGE/"
tar -C "$OUT_DIR" -czf "$TAR_PATH" "atlify-board-${VER}-macos-arm64"
rm -rf "$TAR_STAGE"

echo "==> Packaged:"
echo "    $DMG_PATH"
echo "    $TAR_PATH"
