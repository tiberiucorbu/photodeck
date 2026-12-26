#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

DESKTOP_BIN="$ROOT_DIR/target/release/photodeck-desktop"
HEADLESS_BIN="$ROOT_DIR/target/release/photodeck-headless"

if [[ ! -x "$DESKTOP_BIN" ]]; then
  echo "Building photodeck-desktop (--release)..."
  cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --release -p photodeck-desktop
fi

install -m 755 "$DESKTOP_BIN" "$BIN_DIR/photodeck-desktop"
if [[ -x "$HEADLESS_BIN" ]]; then
  install -m 755 "$HEADLESS_BIN" "$BIN_DIR/photodeck-headless"
fi

install -m 644 "$ROOT_DIR/packaging/linux/photodeck.svg" "$ICON_DIR/photodeck.svg"
install -m 644 "$ROOT_DIR/packaging/linux/photodeck.desktop" "$APP_DIR/photodeck.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" 2>/dev/null || true
fi

echo "Installed PhotoDeck to:"
echo "  Binary : $BIN_DIR/photodeck-desktop"
echo "  Icon   : $ICON_DIR/photodeck.svg"
echo "  Menu   : $APP_DIR/photodeck.desktop"
