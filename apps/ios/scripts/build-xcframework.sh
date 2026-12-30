#!/usr/bin/env bash
# Build AtlifyMobileFFI.xcframework + Swift bindings via BoltFFI and generate Atlify.xcodeproj.
# Run on macOS with Xcode 16+ installed.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../../.." && pwd)"
FFI_DIR="$ROOT_DIR/crates/atlify-mobile-ffi"
IOS_DIR="$ROOT_DIR/apps/ios"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "error: Apple XCFramework builds require macOS with Xcode installed." >&2
  exit 1
fi

echo "==> Ensuring iOS Rust targets are installed..."
rustup target add aarch64-apple-ios aarch64-apple-ios-sim

if ! command -v boltffi >/dev/null 2>&1; then
  echo "==> Installing boltffi_cli..."
  cargo install boltffi_cli --version 0.33.2 --locked
fi

echo "==> Packing Apple XCFramework + Swift bindings via BoltFFI..."
(cd "$FFI_DIR" && boltffi pack apple --release)

if command -v xcodegen >/dev/null 2>&1; then
  echo "==> Generating Atlify.xcodeproj via XcodeGen..."
  (cd "$IOS_DIR" && xcodegen generate)
  echo "==> Ready! Open $IOS_DIR/Atlify.xcodeproj in Xcode."
else
  echo "==> Tip: install xcodegen (brew install xcodegen) to generate Atlify.xcodeproj from project.yml."
fi
