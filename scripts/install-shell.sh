#!/usr/bin/env bash
set -euo pipefail

# Installs standalone Google chrome-headless-shell for Linux (x86_64 / arm64) or macOS (arm64 / x64)
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$(cd "$SCRIPT_DIR/.." && pwd)/bin"
mkdir -p "$BIN_DIR"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Linux-x86_64)   PLATFORM="linux64" ;;
  Linux-aarch64)  PLATFORM="linux-arm64" ;;
  Darwin-arm64)   PLATFORM="mac-arm64" ;;
  Darwin-x86_64)  PLATFORM="mac-x64" ;;
  *) echo "Unsupported platform: $OS-$ARCH" >&2; exit 1 ;;
esac

echo "Resolving latest Stable chrome-headless-shell for $PLATFORM..."
JSON="$(curl -fsSL https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json)"
URL="$(printf '%s' "$JSON" | grep -o "https://[^\"]*chrome-headless-shell-${PLATFORM}\\.zip" | head -n 1)"

echo "Downloading $URL..."
TMP_ZIP="$BIN_DIR/chs.zip"
curl -fL "$URL" -o "$TMP_ZIP"
unzip -qo "$TMP_ZIP" -d "$BIN_DIR"
rm -f "$TMP_ZIP"
chmod +x "$BIN_DIR/chrome-headless-shell-${PLATFORM}/chrome-headless-shell"

echo "Installed: $BIN_DIR/chrome-headless-shell-${PLATFORM}/chrome-headless-shell"
"$BIN_DIR/chrome-headless-shell-${PLATFORM}/chrome-headless-shell" --version
