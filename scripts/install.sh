#!/usr/bin/env sh
set -eu

# Installs the standalone Anthobrowse binary from GitHub Releases and runs `anthobrowse setup`.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Colpan/anthobrowse/main/scripts/install.sh | sh
# Optional env vars:
#   ANTHOBROWSE_VERSION=v0.3.1         Install a specific release tag (default: latest)
#   ANTHOBROWSE_INSTALL_DIR=~/.local/bin
#   ANTHOBROWSE_SKIP_BROWSER=1         Skip downloading chrome-headless-shell

REPO="${ANTHOBROWSE_REPO:-Colpan/anthobrowse}"
INSTALL_DIR="${ANTHOBROWSE_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${ANTHOBROWSE_VERSION:-latest}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Linux-x86_64)   TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64)  TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64|Darwin-x86_64)
    if command -v brew >/dev/null 2>&1; then
      echo "On macOS, install Anthobrowse via Homebrew:"
      echo "  brew tap colpan/anthobrowse https://github.com/${REPO}"
      echo "  brew install anthobrowse"
      echo "  anthobrowse setup"
      exit 0
    elif command -v cargo >/dev/null 2>&1; then
      echo "Building Anthobrowse from source via cargo on macOS..."
      if [ "$VERSION" = "latest" ]; then
        cargo install --git "https://github.com/${REPO}" --features decision --locked
      else
        cargo install --git "https://github.com/${REPO}" --tag "$VERSION" --features decision --locked
      fi
      if [ "${ANTHOBROWSE_SKIP_BROWSER:-0}" != "1" ]; then
        anthobrowse setup
      fi
      exit 0
    else
      echo "On macOS, install Anthobrowse via Homebrew (recommended) or Cargo:" >&2
      echo "  brew tap colpan/anthobrowse https://github.com/${REPO} && brew install anthobrowse && anthobrowse setup" >&2
      echo "  # or with Rust: cargo install --git https://github.com/${REPO} --features decision" >&2
      exit 1
    fi
    ;;
  *)
    echo "Unsupported platform: $OS-$ARCH" >&2
    exit 1
    ;;
esac

ARCHIVE="anthobrowse-${TARGET}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${ARCHIVE} from ${BASE_URL}..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"

if curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt" 2>/dev/null; then
  EXPECTED="$(grep " ${ARCHIVE}\$" "${TMP_DIR}/SHA256SUMS.txt" | awk '{print $1}' | head -n 1 || true)"
  if [ -n "$EXPECTED" ]; then
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
    elif command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
    else
      ACTUAL=""
    fi
    if [ -n "$ACTUAL" ] && [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "Checksum mismatch for ${ARCHIVE}: expected ${EXPECTED}, got ${ACTUAL}" >&2
      exit 1
    fi
  fi
fi

mkdir -p "$INSTALL_DIR"
tar -C "$TMP_DIR" -xzf "${TMP_DIR}/${ARCHIVE}"
install -m 0755 "${TMP_DIR}/anthobrowse-${TARGET}/anthobrowse" "${INSTALL_DIR}/anthobrowse"

echo "Installed: ${INSTALL_DIR}/anthobrowse"
"${INSTALL_DIR}/anthobrowse" --version

if [ "${ANTHOBROWSE_SKIP_BROWSER:-0}" != "1" ]; then
  "${INSTALL_DIR}/anthobrowse" setup
fi

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Add ${INSTALL_DIR} to your PATH to run \`anthobrowse\` directly:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
