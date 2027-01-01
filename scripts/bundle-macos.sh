#!/usr/bin/env bash
# Build and package Tavle.app + drag-to-Applications DMG + CLI tarball for Apple Silicon Macs (arm64).
# Usage:
#   ./scripts/bundle-macos.sh [version] [target]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT_DIR"

VER="${1:-$(awk -F'"' '/^version *=/{print $2; exit}' Cargo.toml)}"
TARGET="${2:-aarch64-apple-darwin}"
OUT_DIR="$ROOT_DIR/dist"
APP_BUNDLE="$OUT_DIR/Tavle.app"
DMG_STAGING="$OUT_DIR/dmg"
DMG_PATH="$OUT_DIR/tavle-${VER}-macos-arm64.dmg"
TAR_STAGE="$OUT_DIR/tavle-${VER}-macos-arm64"
TAR_PATH="$OUT_DIR/tavle-${VER}-macos-arm64.tar.gz"

echo "==> Building Tavle ${VER} for ${TARGET} (Apple Silicon)..."
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build --remap-path-prefix=$ROOT_DIR=/build"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$HOME=/build -ffile-prefix-map=$ROOT_DIR=/build"
cargo build --release --locked --target "$TARGET" --bins

BIN_DIR="$ROOT_DIR/target/${TARGET}/release"
rm -rf "$APP_BUNDLE" "$DMG_STAGING" "$DMG_PATH" "$TAR_STAGE" "$TAR_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$BIN_DIR/tavle-ui" "$APP_BUNDLE/Contents/MacOS/tavle-ui"
cp "$BIN_DIR/tavle" "$APP_BUNDLE/Contents/MacOS/tavle"
cp "$BIN_DIR/atlify-board" "$APP_BUNDLE/Contents/MacOS/atlify-board"
cp "$BIN_DIR/tavle-daemon" "$APP_BUNDLE/Contents/MacOS/tavle-daemon"
chmod +x \
  "$APP_BUNDLE/Contents/MacOS/tavle-ui" \
  "$APP_BUNDLE/Contents/MacOS/tavle" \
  "$APP_BUNDLE/Contents/MacOS/atlify-board" \
  "$APP_BUNDLE/Contents/MacOS/tavle-daemon"

# Strip local symbols to keep the app bundle and DMG compact
strip -x \
  "$APP_BUNDLE/Contents/MacOS/tavle-ui" \
  "$APP_BUNDLE/Contents/MacOS/tavle" \
  "$APP_BUNDLE/Contents/MacOS/atlify-board" \
  "$APP_BUNDLE/Contents/MacOS/tavle-daemon" || true

for bin_name in tavle-ui tavle atlify-board tavle-daemon; do
  bin_path="$APP_BUNDLE/Contents/MacOS/${bin_name}"
  file "$bin_path" | grep -q "arm64"
done

# Compile macOS .icns icon from 1024x1024 source PNG
ICONSET="$OUT_DIR/Tavle.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
for sz in 16 32 128 256 512; do
  sips -z "$sz" "$sz" "$ROOT_DIR/assets/tavle-icon.png" --out "$ICONSET/icon_${sz}x${sz}.png" >/dev/null
  sz2=$((sz * 2))
  sips -z "$sz2" "$sz2" "$ROOT_DIR/assets/tavle-icon.png" --out "$ICONSET/icon_${sz}x${sz}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP_BUNDLE/Contents/Resources/Tavle.icns"
rm -rf "$ICONSET"

python3 - "$VER" <<'PY' > "$APP_BUNDLE/Contents/Info.plist"
import sys
ver = sys.argv[1]
plist = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Tavle</string>
  <key>CFBundleDisplayName</key><string>Tavle</string>
  <key>CFBundleIdentifier</key><string>com.atlify.tavle</string>
  <key>CFBundleVersion</key><string>{ver}</string>
  <key>CFBundleShortVersionString</key><string>{ver}</string>
  <key>CFBundleExecutable</key><string>tavle-ui</string>
  <key>CFBundleIconFile</key><string>Tavle</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>NSLocalNetworkUsageDescription</key><string>Tavle uses your local network to discover and sync encrypted peer-to-peer boards with nearby devices over Iroh QUIC.</string>
</dict>
</plist>
"""
sys.stdout.write(plist)
PY
plutil -lint "$APP_BUNDLE/Contents/Info.plist"

codesign --force --deep --sign - "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

mkdir -p "$DMG_STAGING"
cp -R "$APP_BUNDLE" "$DMG_STAGING/"
ln -s /Applications "$DMG_STAGING/Applications"
# Pass explicit padded image size to avoid macOS 15 hdiutil HFS+ size underestimation.
STAGING_MB="$(du -sm "$DMG_STAGING" | awk '{print $1}')"
DMG_SIZE_MB="$((STAGING_MB + 80))"
hdiutil create -volname "Tavle ${VER}" \
  -srcfolder "$DMG_STAGING" \
  -size "${DMG_SIZE_MB}m" \
  -ov -format UDZO \
  "$DMG_PATH"
rm -rf "$DMG_STAGING"

mkdir -p "$TAR_STAGE"
cp "$BIN_DIR/tavle" "$BIN_DIR/atlify-board" "$BIN_DIR/tavle-ui" "$BIN_DIR/tavle-daemon" "$TAR_STAGE/"
cp "$ROOT_DIR/README.md" "$ROOT_DIR/LICENSE" "$TAR_STAGE/"
tar -C "$OUT_DIR" -czf "$TAR_PATH" "tavle-${VER}-macos-arm64"
rm -rf "$TAR_STAGE"

echo "==> Packaged:"
echo "    $DMG_PATH"
echo "    $TAR_PATH"
