#!/usr/bin/env bash
# Tavle installer for macOS (Apple Silicon / M-series) and Linux (x86_64).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/atlifylabs/tavle/main/install.sh | bash
#
# Optional environment variables:
#   TAVLE_VERSION   Specific tag to install (e.g. v0.1.0). Defaults to latest release.
#   TAVLE_BIN_DIR   Directory for CLI binaries/symlinks (default: ~/.local/bin, or /usr/local/bin if writable).
#   TAVLE_APP_DIR   macOS Applications directory (default: /Applications, falls back to ~/Applications).
#   TAVLE_CLI_ONLY  Set to 1 on macOS to install only CLI binaries instead of Tavle.app.

set -euo pipefail

REPO="atlifylabs/tavle"
TAVLE_VERSION="${TAVLE_VERSION:-${ATLIFY_BOARD_VERSION:-}}"
TAVLE_APP_DIR="${TAVLE_APP_DIR:-${ATLIFY_BOARD_APP_DIR:-}}"
TAVLE_BIN_DIR="${TAVLE_BIN_DIR:-${ATLIFY_BOARD_BIN_DIR:-}}"
TAVLE_CLI_ONLY="${TAVLE_CLI_ONLY:-${ATLIFY_BOARD_CLI_ONLY:-0}}"
TMP_DIR=""
MOUNT_DIR=""

cleanup() {
  if [ -n "$MOUNT_DIR" ] && [ -d "$MOUNT_DIR" ]; then
    hdiutil detach "$MOUNT_DIR" -quiet >/dev/null 2>&1 || true
  fi
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT

say() {
  printf '==> %s\n' "$*"
}

err() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    err "required command not found: $1"
  fi
}

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    printf ''
  fi
}

verify_checksum() {
  local file_path="$1"
  local asset_name="$2"
  local sums_path="$3"

  if [ ! -f "$sums_path" ]; then
    return 0
  fi

  local expected
  expected="$(awk -v name="$asset_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$sums_path")"
  if [ -z "$expected" ]; then
    return 0
  fi

  local actual
  actual="$(sha256_file "$file_path")"
  if [ -z "$actual" ]; then
    return 0
  fi

  if [ "$expected" != "$actual" ]; then
    err "SHA-256 mismatch for ${asset_name} (expected ${expected}, got ${actual})"
  fi
  say "Verified SHA-256 checksum for ${asset_name}"
}

resolve_version() {
  if [ -n "${TAVLE_VERSION:-}" ]; then
    case "$TAVLE_VERSION" in
      v*) printf '%s\n' "$TAVLE_VERSION" ;;
      *)  printf 'v%s\n' "$TAVLE_VERSION" ;;
    esac
    return 0
  fi

  local api_url="https://api.github.com/repos/${REPO}/releases/latest"
  local tag
  tag="$(curl -fsSL "$api_url" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  if [ -z "$tag" ]; then
    err "failed to resolve latest release tag from ${api_url} (set TAVLE_VERSION=v0.1.0 to override)"
  fi
  printf '%s\n' "$tag"
}

choose_bin_dir() {
  if [ -n "${TAVLE_BIN_DIR:-}" ]; then
    printf '%s\n' "$TAVLE_BIN_DIR"
    return 0
  fi
  if [ -d "/usr/local/bin" ] && [ -w "/usr/local/bin" ]; then
    printf '/usr/local/bin\n'
    return 0
  fi
  printf '%s/.local/bin\n' "$HOME"
}

choose_macos_app_dir() {
  if [ -n "${TAVLE_APP_DIR:-}" ]; then
    printf '%s\n' "$TAVLE_APP_DIR"
    return 0
  fi
  if [ -d "/Applications" ] && [ -w "/Applications" ]; then
    printf '/Applications\n'
    return 0
  fi
  printf '%s/Applications\n' "$HOME"
}

# Version 0.2.0 has the Tavle archive name but only the original CLI executable.
install_binaries() {
  local stage="$1" bin_dir="$2" cli="tavle"
  if [ ! -f "$stage/$cli" ]; then cli="atlify-board"; fi
  install -m 755 "$stage/$cli" "$bin_dir/tavle"
  if [ -f "$stage/atlify-board" ]; then
    install -m 755 "$stage/atlify-board" "$bin_dir/atlify-board"
  fi
  install -m 755 "$stage/tavle-ui" "$bin_dir/tavle-ui"
  install -m 755 "$stage/tavle-daemon" "$bin_dir/tavle-daemon"
}

main() {
  need_cmd curl

  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"

  local tag ver
  tag="$(resolve_version)"
  ver="${tag#v}"

  TMP_DIR="$(mktemp -d)"
  local base_url="https://github.com/${REPO}/releases/download/${tag}"
  local sums_path="${TMP_DIR}/SHA256SUMS.txt"
  curl -fsSL "${base_url}/SHA256SUMS.txt" -o "$sums_path" 2>/dev/null || true

  local bin_dir
  bin_dir="$(choose_bin_dir)"
  mkdir -p "$bin_dir"

  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64)
      if [ "${TAVLE_CLI_ONLY:-0}" = "1" ]; then
        need_cmd tar
        local asset="tavle-${ver}-macos-arm64.tar.gz"
        say "Downloading ${asset} (${tag})..."
        curl -fL --progress-bar "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
        verify_checksum "${TMP_DIR}/${asset}" "$asset" "$sums_path"
        tar -xzf "${TMP_DIR}/${asset}" -C "$TMP_DIR"
        local stage="${TMP_DIR}/tavle-${ver}-macos-arm64"
        install_binaries "$stage" "$bin_dir"
        xattr -dr com.apple.quarantine "${bin_dir}/atlify-board" "${bin_dir}/tavle" "${bin_dir}/tavle-ui" "${bin_dir}/tavle-daemon" >/dev/null 2>&1 || true
        say "Installed CLI binaries into ${bin_dir}"
      else
        need_cmd hdiutil
        local asset="tavle-${ver}-macos-arm64.dmg"
        say "Downloading ${asset} (${tag})..."
        curl -fL --progress-bar "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
        verify_checksum "${TMP_DIR}/${asset}" "$asset" "$sums_path"

        MOUNT_DIR="${TMP_DIR}/mnt"
        mkdir -p "$MOUNT_DIR"
        say "Mounting ${asset}..."
        hdiutil attach "${TMP_DIR}/${asset}" -mountpoint "$MOUNT_DIR" -nobrowse -quiet

        local app_dir
        app_dir="$(choose_macos_app_dir)"
        mkdir -p "$app_dir"
        local dest_app="${app_dir}/Tavle.app"
        [ -x "$MOUNT_DIR/Tavle.app/Contents/MacOS/tavle-ui" ] || err "Tavle.app missing from disk image"
        if [ -e "$dest_app" ]; then
          local bundle_id
          bundle_id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$dest_app/Contents/Info.plist" || true)"
          [ "$bundle_id" = "com.atlify.tavle" ] || err "Unrecognized app at $dest_app"
          rm -rf "$dest_app"
        fi
        say "Installing Tavle.app to ${dest_app}..."
        ditto "${MOUNT_DIR}/Tavle.app" "$dest_app"
        hdiutil detach "$MOUNT_DIR" -quiet
        MOUNT_DIR=""

        # Clear Gatekeeper quarantine for ad-hoc signed Apple Silicon bundle
        xattr -dr com.apple.quarantine "$dest_app" >/dev/null 2>&1 || true

        local cli_path="$dest_app/Contents/MacOS/tavle"
        if [ ! -x "$cli_path" ]; then cli_path="$dest_app/Contents/MacOS/atlify-board"; fi
        ln -sf "$cli_path" "$bin_dir/tavle"
        if [ -x "$dest_app/Contents/MacOS/atlify-board" ]; then
          ln -sf "$dest_app/Contents/MacOS/atlify-board" "$bin_dir/atlify-board"
        fi
        ln -sf "${dest_app}/Contents/MacOS/tavle-ui" "${bin_dir}/tavle-ui"
        ln -sf "${dest_app}/Contents/MacOS/tavle-daemon" "${bin_dir}/tavle-daemon"
        say "Installed ${dest_app} and linked CLI commands in ${bin_dir}"
      fi
      ;;

    Darwin:*)
      err "Tavle prebuilt macOS releases target Apple Silicon (M-series, arm64). Detected architecture: ${arch}. Build from source with: cargo build --release --workspace"
      ;;

    Linux:x86_64|Linux:amd64)
      need_cmd tar
      local asset="tavle-${ver}-linux-x86_64.tar.gz"
      say "Downloading ${asset} (${tag})..."
      curl -fL --progress-bar "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
      verify_checksum "${TMP_DIR}/${asset}" "$asset" "$sums_path"
      tar -xzf "${TMP_DIR}/${asset}" -C "$TMP_DIR"
      local stage="${TMP_DIR}/tavle-${ver}-linux-x86_64"
      install_binaries "$stage" "$bin_dir"
      say "Installed tavle, tavle-ui, and tavle-daemon into ${bin_dir}"
      ;;

    *)
      err "No prebuilt binary for ${os}/${arch}. Build from source with: cargo build --release --workspace"
      ;;
  esac

  case ":${PATH}:" in
    *":${bin_dir}:"*) ;;
    *)
      printf '\n'
      printf 'Note: %s is not currently in your PATH.\n' "$bin_dir"
      printf 'Add it to your shell profile:\n'
      printf '  export PATH="%s:$PATH"\n' "$bin_dir"
      ;;
  esac

  printf '\n'
  say "Tavle ${tag} installed successfully!"
  if [ "$os" = "Darwin" ] && [ "${TAVLE_CLI_ONLY:-0}" != "1" ]; then
    printf '  Launch desktop app: open -a Tavle   (or: tavle ui)\n'
  else
    printf '  Launch desktop app: tavle ui\n'
  fi
  printf '  CLI help:           tavle --help\n'
}

main "$@"
