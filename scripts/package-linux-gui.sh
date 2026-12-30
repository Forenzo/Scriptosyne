#!/usr/bin/env bash
set -euo pipefail

# Build and package lightweight Linux FLTK frontend + XDG desktop integration
# Usage: ./scripts/package-linux-gui.sh [--static]

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

STATIC_MODE=0
if [[ "${1:-}" == "--static" ]]; then
  STATIC_MODE=1
fi

echo "==> Building Rust release engine (scsc, scsr, scs)..."
cargo build --release --locked --offline

if ! command -v fltk-config >/dev/null 2>&1; then
  echo "Error: fltk-config not found. Install FLTK development headers (e.g., sudo apt-get install libfltk1.3-dev)."
  exit 1
fi

DIST_DIR="$ROOT_DIR/dist/linux"
rm -rf "$DIST_DIR"
mkdir -p "$DIST_DIR/bin" "$DIST_DIR/share/applications" "$DIST_DIR/share/mime/packages" "$DIST_DIR/share/icons"

CXXFLAGS="$(fltk-config --use-images --cxxflags)"
if [[ "$STATIC_MODE" -eq 1 ]]; then
  echo "==> Compiling scriptosyne-gui with static FLTK linking..."
  LDFLAGS="$(fltk-config --use-images --ldstaticflags)"
else
  echo "==> Compiling scriptosyne-gui with dynamic FLTK linking..."
  LDFLAGS="$(fltk-config --use-images --ldflags)"
fi

# shellcheck disable=SC2086
c++ -O2 -Os -ffunction-sections -fdata-sections -Wl,--gc-sections -s \
  $CXXFLAGS gui/linux-fltk/main.cpp $LDFLAGS -o "$DIST_DIR/bin/scriptosyne-gui"

cp target/release/scs "$DIST_DIR/bin/scs"
cp target/release/scsr "$DIST_DIR/bin/scsr"
cp target/release/scsc "$DIST_DIR/bin/scsc"
[[ -f target/release/scs-mount-fuse ]] && cp target/release/scs-mount-fuse "$DIST_DIR/bin/scs-mount-fuse"
cp gui/linux-fltk/scriptosyne.desktop "$DIST_DIR/share/applications/scriptosyne.desktop"
cp gui/linux-fltk/scriptosyne-mime.xml "$DIST_DIR/share/mime/packages/scriptosyne.xml"
cp -R assets/icons/linux/hicolor "$DIST_DIR/share/icons/hicolor"

echo ""
echo "==> Packaged Linux distribution in $DIST_DIR"
echo "Frontend executable size: $(stat -c%s "$DIST_DIR/bin/scriptosyne-gui") bytes"
echo "Shared library dependencies:"
ldd "$DIST_DIR/bin/scriptosyne-gui" | head -n 20 || true
echo "Complete distribution size: $(du -sh "$DIST_DIR" | awk '{print $1}')"
