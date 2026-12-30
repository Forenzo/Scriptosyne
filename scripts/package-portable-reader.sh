#!/usr/bin/env bash
set -euo pipefail

# Build a portable Scriptosyne reader distribution (no compiler required).
# Produces dist/portable-reader/<OS>/ containing scsr, README.txt, START_HERE.html,
# and optional reconstruction tools (dwarfsck, dwarfsextract, djxl) if present on PATH.
#
# NOTE: Do NOT claim a reader package is self-contained until tested on a clean
# machine without separately installed DwarFS or JPEG XL utilities.

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

OS_NAME="$(uname -s)"
case "$OS_NAME" in
  Darwin) PLAT="macOS" ;;
  Linux)  PLAT="Linux" ;;
  *)      PLAT="$OS_NAME" ;;
esac

echo "==> Building portable reader binary (scsr, release, offline)..."
cargo build --release --bin scsr --locked --offline

OUT_DIR="$ROOT_DIR/dist/portable-reader/$PLAT"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR/bin"

cp target/release/scsr "$OUT_DIR/bin/scsr"

BUNDLED_TOOLS=()
MISSING_TOOLS=()
for tool in dwarfsck dwarfsextract djxl; do
  if command -v "$tool" >/dev/null 2>&1; then
    cp "$(command -v "$tool")" "$OUT_DIR/bin/$tool"
    BUNDLED_TOOLS+=("$tool")
  else
    MISSING_TOOLS+=("$tool")
  fi
done

cat > "$OUT_DIR/README.txt" <<EOF
Scriptosyne Portable Reader ($PLAT)
===================================

Offline verification, listing, and bit-perfect extraction of Scriptosyne (.scs)
archives without installing the compiler or requiring administrative privileges.

Usage:
  ./bin/scsr check  /path/to/SCRIPTOSYNE/disc.scs
  ./bin/scsr list   /path/to/SCRIPTOSYNE/disc.scs
  ./bin/scsr extract /path/to/SCRIPTOSYNE/disc.scs ./restored

Bundled helper binaries: ${BUNDLED_TOOLS[*]:-none}
Missing helper binaries: ${MISSING_TOOLS[*]:-none}

macOS Gatekeeper / Code-Signing Note:
  Unsigned binaries copied from optical media may be quarantined by macOS Gatekeeper.
  No automatic execution is assumed; inspect or allow explicitly in System Settings ->
  Privacy & Security or run from Terminal after verifying checksums.
EOF

echo ""
echo "==> Packaged portable reader in $OUT_DIR"
echo "scsr binary size: $(wc -c < "$OUT_DIR/bin/scsr") bytes"
echo "Total portable reader package size: $(du -sh "$OUT_DIR" | awk '{print $1}')"
echo "Bundled tools: ${BUNDLED_TOOLS[*]:-none}"
if [[ ${#MISSING_TOOLS[@]} -gt 0 ]]; then
  echo "WARNING: Missing tools (${MISSING_TOOLS[*]}). Package is NOT self-contained until bundled and tested on a clean host."
fi
