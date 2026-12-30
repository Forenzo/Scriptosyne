#!/usr/bin/env bash
set -euo pipefail

# Scriptosyne Linux build & dependency check script

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> Scriptosyne Linux setup"

if ! command -v cargo >/dev/null 2>&1; then
  echo "Rust toolchain (cargo/rustc 1.85+) is required."
  exit 1
fi

echo "==> Building Scriptosyne release binaries (scsc, scsr, scs)..."
cargo build --release --locked --offline

if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists fuse; then
  echo "==> Building scs-mount-fuse against libfuse2..."
  # shellcheck disable=SC2046
  cc -O2 -Wall -Wextra -DFUSE_USE_VERSION=26 -D_FILE_OFFSET_BITS=64 \
    $(pkg-config fuse --cflags) fuse/scs_fuse.c $(pkg-config fuse --libs) \
    -lpthread -o target/release/scs-mount-fuse
  echo "Built target/release/scs-mount-fuse"
else
  echo "==> libfuse2 dev package not found; skipping scs-mount-fuse (CLI 'scs' works without FUSE)."
fi

echo ""
echo "==> Tool check:"
for tool in mkdwarfs dwarfsck dwarfsextract cjxl djxl xorriso growisofs eject; do
  if command -v "$tool" >/dev/null 2>&1; then
    echo "  [OK] $tool -> $(command -v "$tool")"
  else
    echo "  [OPTIONAL/MISSING] $tool"
  fi
done

echo ""
echo "Add to PATH: export PATH=\"$ROOT_DIR/target/release:\$PATH\""
