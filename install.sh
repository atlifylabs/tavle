#!/usr/bin/env bash
# atlify-board installer for macOS (Apple Silicon / M-series) and Linux (x86_64).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/kongeskog/atlify-board/main/install.sh | bash
#
# Optional environment variables:
#   ATLIFY_BOARD_VERSION   Specific tag to install (e.g. v0.1.0). Defaults to latest release.
#   ATLIFY_BOARD_BIN_DIR   Directory for CLI binaries/symlinks (default: ~/.local/bin, or /usr/local/bin if writable).
#   ATLIFY_BOARD_APP_DIR   macOS Applications directory (default: /Applications, falls back to ~/Applications).
#   ATLIFY_BOARD_CLI_ONLY  Set to 1 on macOS to install only CLI binaries instead of atlify-board.app.

set -euo pipefail

REPO="kongeskog/atlify-board"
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
  if [ -n "${ATLIFY_BOARD_VERSION:-}" ]; then
    case "$ATLIFY_BOARD_VERSION" in
      v*) printf '%s\n' "$ATLIFY_BOARD_VERSION" ;;
      *)  printf 'v%s\n' "$ATLIFY_BOARD_VERSION" ;;
    esac
    return 0
  fi

  local api_url="https://api.github.com/repos/${REPO}/releases/latest"
  local tag
  tag="$(curl -fsSL "$api_url" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  if [ -z "$tag" ]; then
    err "failed to resolve latest release tag from ${api_url} (set ATLIFY_BOARD_VERSION=v0.1.0 to override)"
  fi
  printf '%s\n' "$tag"
}

choose_bin_dir() {
  if [ -n "${ATLIFY_BOARD_BIN_DIR:-}" ]; then
    printf '%s\n' "$ATLIFY_BOARD_BIN_DIR"
    return 0
  fi
  if [ -d "/usr/local/bin" ] && [ -w "/usr/local/bin" ]; then
    printf '/usr/local/bin\n'
    return 0
  fi
  printf '%s/.local/bin\n' "$HOME"
}

choose_macos_app_dir() {
  if [ -n "${ATLIFY_BOARD_APP_DIR:-}" ]; then
    printf '%s\n' "$ATLIFY_BOARD_APP_DIR"
    return 0
  fi
  if [ -d "/Applications" ] && [ -w "/Applications" ]; then
    printf '/Applications\n'
    return 0
  fi
  printf '%s/Applications\n' "$HOME"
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
      if [ "${ATLIFY_BOARD_CLI_ONLY:-0}" = "1" ]; then
        need_cmd tar
        local asset="atlify-board-${ver}-macos-arm64.tar.gz"
        say "Downloading ${asset} (${tag})..."
        curl -fL --progress-bar "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
        verify_checksum "${TMP_DIR}/${asset}" "$asset" "$sums_path"
        tar -xzf "${TMP_DIR}/${asset}" -C "$TMP_DIR"
        local stage="${TMP_DIR}/atlify-board-${ver}-macos-arm64"
        install -m 755 "${stage}/atlify-board" "${bin_dir}/atlify-board"
        install -m 755 "${stage}/atlify-board-ui" "${bin_dir}/atlify-board-ui"
        install -m 755 "${stage}/atlify-board-daemon" "${bin_dir}/atlify-board-daemon"
        xattr -dr com.apple.quarantine "${bin_dir}/atlify-board" "${bin_dir}/atlify-board-ui" "${bin_dir}/atlify-board-daemon" >/dev/null 2>&1 || true
        say "Installed CLI binaries into ${bin_dir}"
      else
        need_cmd hdiutil
        local asset="atlify-board-${ver}-macos-arm64.dmg"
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
        local dest_app="${app_dir}/atlify-board.app"
        rm -rf "$dest_app"
        say "Installing atlify-board.app to ${dest_app}..."
        ditto "${MOUNT_DIR}/atlify-board.app" "$dest_app"
        hdiutil detach "$MOUNT_DIR" -quiet
        MOUNT_DIR=""

        # Clear Gatekeeper quarantine for ad-hoc signed Apple Silicon bundle
        xattr -dr com.apple.quarantine "$dest_app" >/dev/null 2>&1 || true

        ln -sf "${dest_app}/Contents/MacOS/atlify-board" "${bin_dir}/atlify-board"
        ln -sf "${dest_app}/Contents/MacOS/atlify-board-ui" "${bin_dir}/atlify-board-ui"
        ln -sf "${dest_app}/Contents/MacOS/atlify-board-daemon" "${bin_dir}/atlify-board-daemon"
        say "Installed ${dest_app} and linked CLI commands in ${bin_dir}"
      fi
      ;;

    Darwin:*)
      err "atlify-board prebuilt macOS releases target Apple Silicon (M-series, arm64). Detected architecture: ${arch}. Build from source with: cargo build --release --workspace"
      ;;

    Linux:x86_64|Linux:amd64)
      need_cmd tar
      local asset="atlify-board-${ver}-linux-x86_64.tar.gz"
      say "Downloading ${asset} (${tag})..."
      curl -fL --progress-bar "${base_url}/${asset}" -o "${TMP_DIR}/${asset}"
      verify_checksum "${TMP_DIR}/${asset}" "$asset" "$sums_path"
      tar -xzf "${TMP_DIR}/${asset}" -C "$TMP_DIR"
      local stage="${TMP_DIR}/atlify-board-${ver}-linux-x86_64"
      install -m 755 "${stage}/atlify-board" "${bin_dir}/atlify-board"
      install -m 755 "${stage}/atlify-board-ui" "${bin_dir}/atlify-board-ui"
      install -m 755 "${stage}/atlify-board-daemon" "${bin_dir}/atlify-board-daemon"
      say "Installed atlify-board, atlify-board-ui, and atlify-board-daemon into ${bin_dir}"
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
  say "atlify-board ${tag} installed successfully!"
  if [ "$os" = "Darwin" ] && [ "${ATLIFY_BOARD_CLI_ONLY:-0}" != "1" ]; then
    printf '  Launch desktop app: open -a atlify-board   (or: atlify-board ui)\n'
  else
    printf '  Launch desktop app: atlify-board ui\n'
  fi
  printf '  CLI help:           atlify-board --help\n'
}

main "$@"
