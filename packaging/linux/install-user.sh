#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"

PROFILE="release"
RUN_AFTER=false
BUILD_HEADLESS=true

for arg in "$@"; do
  case "$arg" in
    --dev|--debug)
      PROFILE="debug"
      ;;
    --release)
      PROFILE="release"
      ;;
    --run)
      RUN_AFTER=true
      ;;
    --desktop-only)
      BUILD_HEADLESS=false
      ;;
    -h|--help)
      echo "Usage: $0 [--dev|--release] [--desktop-only] [--run]"
      echo "  --dev           Fast incremental debug build + reinstall (~2-5s)"
      echo "  --release       Optimized LTO release build + reinstall (default)"
      echo "  --desktop-only  Build & install only photodeck-desktop"
      echo "  --run           Launch photodeck-desktop immediately after installing"
      exit 0
      ;;
  esac
done

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

CARGO_ARGS=(build --manifest-path "$ROOT_DIR/Cargo.toml" -p photodeck-desktop)
if [[ "$BUILD_HEADLESS" == "true" ]]; then
  CARGO_ARGS+=(-p photodeck-headless)
fi
if [[ "$PROFILE" == "release" ]]; then
  CARGO_ARGS+=(--release)
fi

echo "Building PhotoDeck ($PROFILE)..."
cargo "${CARGO_ARGS[@]}"

OUT_DIR="$ROOT_DIR/target/$PROFILE"
atomic_install() {
  local src="$1"
  local dst="$2"
  local tmp="${dst}.tmp.$$"
  install -m 755 "$src" "$tmp"
  mv -f "$tmp" "$dst"
}

atomic_install "$OUT_DIR/photodeck-desktop" "$BIN_DIR/photodeck-desktop"
if [[ "$BUILD_HEADLESS" == "true" && -x "$OUT_DIR/photodeck-headless" ]]; then
  atomic_install "$OUT_DIR/photodeck-headless" "$BIN_DIR/photodeck-headless"
fi

install -m 644 "$ROOT_DIR/packaging/linux/photodeck.svg" "$ICON_DIR/photodeck.svg"
sed "s|^Exec=.*|Exec=${BIN_DIR}/photodeck-desktop %U|" \
  "$ROOT_DIR/packaging/linux/photodeck.desktop" > "$APP_DIR/photodeck.desktop"
chmod 644 "$APP_DIR/photodeck.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APP_DIR" 2>/dev/null || true
fi

echo "Installed PhotoDeck ($PROFILE) to:"
echo "  Desktop  : $BIN_DIR/photodeck-desktop"
if [[ "$BUILD_HEADLESS" == "true" ]]; then
  echo "  Headless : $BIN_DIR/photodeck-headless"
fi
echo "  Icon     : $ICON_DIR/photodeck.svg"
echo "  Menu     : $APP_DIR/photodeck.desktop"

if [[ "$RUN_AFTER" == "true" ]]; then
  exec "$BIN_DIR/photodeck-desktop"
fi
