#!/usr/bin/env bash
set -euo pipefail

# Scriptosyne native ARM64 macOS installation & build script
# Target: Apple Silicon (M2), macOS 27, LG GP57EB40, 8 cm 1.46 GB DVD-RW

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> Scriptosyne macOS (ARM64) setup"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "Warning: This script is intended for macOS (detected $(uname -s))."
fi

ARCH="$(uname -m)"
echo "Detected architecture: $ARCH"

# 1. Check Homebrew
if ! command -v brew >/dev/null 2>&1; then
  echo "Homebrew is not installed. Install it from https://brew.sh or install rust, dwarfs, and jpeg-xl manually."
  exit 1
fi

# 2. Install minimal required external tools (no Electron, no background daemons)
if ! command -v cargo >/dev/null 2>&1; then
  echo "==> Installing Rust toolchain..."
  brew install rust
fi

if ! command -v mkdwarfs >/dev/null 2>&1; then
  echo "==> Installing DwarFS directly via Homebrew..."
  brew install dwarfs
fi

if ! command -v cjxl >/dev/null 2>&1; then
  echo "==> Installing jpeg-xl (cjxl/djxl) for lossless JPEG transcoding..."
  brew install jpeg-xl
fi

# 3. Build native ARM64 release binaries (zero Cargo dependencies, fully offline)
echo "==> Building Scriptosyne release binaries (scsc, scsr, scs)..."
cargo build --release --locked --offline

# 4. Optionally build native macFUSE Finder bridge if macFUSE headers/libs are present
FUSE_INC=""
FUSE_LIB=""
if [[ -d "/usr/local/include/fuse" && -f "/usr/local/lib/libfuse.dylib" ]]; then
  FUSE_INC="/usr/local/include/fuse"
  FUSE_LIB="/usr/local/lib"
elif [[ -d "/Library/Frameworks/macFUSE.framework/Headers" ]]; then
  FUSE_INC="/Library/Frameworks/macFUSE.framework/Headers"
  FUSE_LIB="/usr/local/lib"
fi

if [[ -n "$FUSE_INC" && -d "$FUSE_LIB" ]]; then
  echo "==> Building scs-mount-fuse against macFUSE ($FUSE_INC)..."
  cc -O2 -Wall -Wextra -DFUSE_USE_VERSION=26 -D_FILE_OFFSET_BITS=64 \
    -I"$FUSE_INC" -L"$FUSE_LIB" \
    fuse/scs_fuse.c -lfuse -lpthread \
    -o target/release/scs-mount-fuse
  echo "Built target/release/scs-mount-fuse"
else
  echo "==> macFUSE not detected; skipping scs-mount-fuse (CLI 'scs' works without macFUSE)."
  echo "    To enable writable Finder mounting, install macFUSE (https://macfuse.github.io) and re-run this script."
fi

echo ""
echo "==> Installed binaries in $ROOT_DIR/target/release:"
ls -lh target/release/scsc target/release/scsr target/release/scs 2>/dev/null || true
[[ -f target/release/scs-mount-fuse ]] && ls -lh target/release/scs-mount-fuse

echo ""
echo "==> Tool check:"
for tool in mkdwarfs dwarfsck dwarfsextract cjxl djxl hdiutil drutil; do
  if command -v "$tool" >/dev/null 2>&1; then
    echo "  [OK] $tool -> $(command -v "$tool")"
  else
    echo "  [MISSING] $tool"
  fi
done

echo ""
echo "Add to PATH: export PATH=\"$ROOT_DIR/target/release:\$PATH\""
