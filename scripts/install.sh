#!/usr/bin/env bash
set -euo pipefail

REPO="${BRAKECHECK_REPO:-btsouth/brakecheck}"
VERSION="${BRAKECHECK_VERSION:-latest}"
INSTALL_DIR="${BRAKECHECK_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Linux-x86_64)  TARGET="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64) TARGET="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  *)
    echo "Unsupported platform: $OS-$ARCH. Install with: cargo install --locked brakecheck" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/brakecheck-${TARGET}.tar.gz"
else
  URL="https://github.com/${REPO}/releases/download/${VERSION}/brakecheck-${TARGET}.tar.gz"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading brakecheck (${TARGET})..."
curl -fsSL "$URL" -o "$TMP/brakecheck.tar.gz"
tar -xzf "$TMP/brakecheck.tar.gz" -C "$TMP"

mkdir -p "$INSTALL_DIR"
mv "$TMP/brakecheck" "$INSTALL_DIR/brakecheck"
chmod +x "$INSTALL_DIR/brakecheck"

echo "Installed brakecheck to ${INSTALL_DIR}/brakecheck"
if ! command -v brakecheck >/dev/null 2>&1; then
  echo "Add ${INSTALL_DIR} to your PATH to run 'brakecheck' directly."
fi
