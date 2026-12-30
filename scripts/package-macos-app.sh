#!/usr/bin/env bash
set -euo pipefail

# Build and package native ARM64 macOS Scriptosyne.app (SwiftUI/AppKit + Rust engine)

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "Error: scripts/package-macos-app.sh must be run on macOS."
  exit 1
fi

echo "==> Building Rust release engine (scsc, scsr, scs)..."
cargo build --release --locked --offline

APP_DIR="$ROOT_DIR/dist/Scriptosyne.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

echo "==> Compiling native SwiftUI/AppKit frontend (arm64)..."
swiftc -O -whole-module-optimization -parse-as-library \
  -target arm64-apple-macos14.0 \
  gui/macos/Sources/ScriptosyneSymbolView.swift \
  gui/macos/Sources/EngineClient.swift \
  gui/macos/Sources/ScriptosyneApp.swift \
  -framework SwiftUI -framework AppKit -framework UniformTypeIdentifiers -framework UserNotifications \
  -o "$APP_DIR/Contents/MacOS/Scriptosyne"

strip -x "$APP_DIR/Contents/MacOS/Scriptosyne" || true

cp gui/macos/Info.plist "$APP_DIR/Contents/Info.plist"
cp target/release/scs "$APP_DIR/Contents/MacOS/scs"
cp target/release/scsr "$APP_DIR/Contents/MacOS/scsr"
cp target/release/scsc "$APP_DIR/Contents/MacOS/scsc"
[[ -f target/release/scs-mount-fuse ]] && cp target/release/scs-mount-fuse "$APP_DIR/Contents/MacOS/scs-mount-fuse"
cp assets/icons/Scriptosyne.icns "$APP_DIR/Contents/Resources/Scriptosyne.icns"
cp assets/brand/scriptosyne-emblem-512.png "$APP_DIR/Contents/Resources/ScriptosyneEmblem.png"

echo ""
echo "==> Packaged $APP_DIR"
echo "Frontend executable size: $(stat -f%z "$APP_DIR/Contents/MacOS/Scriptosyne") bytes"
echo "Complete .app bundle size: $(du -sh "$APP_DIR" | awk '{print $1}')"
