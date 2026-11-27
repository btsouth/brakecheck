#!/usr/bin/env bash
set -euo pipefail

REPO="${BRAKECHECK_REPO:-btsouth/brakecheck}"
VERSION="${BRAKECHECK_VERSION:-latest}"
INSTALL_DIR="${BRAKECHECK_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Linux-x86_64)  TARGET="x86_64-unknown-linux-musl" ;;
  Linux-aarch64) TARGET="aarch64-unknown-linux-musl" ;;
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  *)
    echo "Unsupported platform: $OS-$ARCH. Install from source with: cargo install --locked --git https://github.com/${REPO}" >&2
    exit 1
    ;;
esac

ARCHIVE="brakecheck-${TARGET}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading brakecheck (${TARGET})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "$TMP/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "$TMP/SHA256SUMS.txt"

EXPECTED="$(awk -v f="$ARCHIVE" '$2 == f {print $1}' "$TMP/SHA256SUMS.txt")"
if [ -z "$EXPECTED" ]; then
  echo "Checksum entry for ${ARCHIVE} not found in SHA256SUMS.txt" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP/${ARCHIVE}" | awk '{print $1}')"
else
  ACTUAL="$(shasum -a 256 "$TMP/${ARCHIVE}" | awk '{print $1}')"
fi
if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "Checksum verification failed for ${ARCHIVE}: expected ${EXPECTED}, got ${ACTUAL}" >&2
  exit 1
fi

tar -xzf "$TMP/${ARCHIVE}" -C "$TMP"

mkdir -p "$INSTALL_DIR"
mv "$TMP/brakecheck" "$INSTALL_DIR/brakecheck"
chmod +x "$INSTALL_DIR/brakecheck"

echo "Installed brakecheck to ${INSTALL_DIR}/brakecheck"
if ! command -v brakecheck >/dev/null 2>&1; then
  echo "Add ${INSTALL_DIR} to your PATH to run 'brakecheck' directly."
fi
