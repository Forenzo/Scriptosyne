# Manual macOS Hardware Validation Checklist (v0.3.0-alpha.1)

Target hardware: **Apple MacBook Air M2, macOS 27, LG HL-DT-ST DVDRAM GP57EB40 (RF01), existing Generation 2 8 cm DVD-RW v2 (CMCW02)**.

> **Safety Notice:** Physical recording and destructive tests require explicit operator authorization and are never executed automatically.

## Build & Setup

1. Pull branch `feat/native-optical-integration`.
2. Run `./scripts/install-macos.sh` (verifies `brew install dwarfs` without obsolete tap and compiles `scs-mount-fuse` with `-DFUSE_USE_VERSION=26 -D_FILE_OFFSET_BITS=64`).
3. Run `./scripts/package-macos-app.sh` (verifies SwiftUI builds cleanly without `@State` macro errors and produces `dist/Scriptosyne.app`).
4. Run `python3 benchmarks/measure_v03_perf.py` and record native ARM64 bundle size, startup latency, and RAM.

## Principal Direct Finder Experience (Zero Terminal Required)

- [ ] Launch `dist/Scriptosyne.app` on a clean local workspace (do not reuse the previous workspace).
- [ ] Insert the existing Generation 2 8 cm DVD-RW disc into the LG GP57EB40.
- [ ] Verify Scriptosyne detects the physical disc automatically via `NSWorkspace` volume notification and displays its disc label, `disc_id`, Generation 2, **Physical** badge, **Read-Only** badge, and accurate physical capacity (`1,466,761,216 bytes`, not `0 bytes free`!).
- [ ] Click **Open in Finder** (uses direct `scs mount-ro` against `/Volumes/.../SCRIPTOSYNE/disc.scs` without initializing a writable workspace or extracting the full archive).
- [ ] Browse `Photographs/` and `Documents/` directly in Finder.
- [ ] Preview a JPEG photograph with Finder Quick Look (spacebar) and confirm thumbnails load cleanly.
- [ ] Open the `.docx` document directly from the virtual Finder volume.
- [ ] Copy files from the virtual volume to a local folder and verify reconstructed SHA-256 hashes match the originals bit-for-bit.
- [ ] Click **Eject** in Scriptosyne and confirm the virtual Finder volume unmounts cleanly and the physical 8 cm DVD-RW ejects safely.
- [ ] Reinsert the physical disc and confirm Scriptosyne detects and reopens it cleanly without relying on any previous local workspace.
- [ ] Double-click a standalone `.scs` file in Finder and confirm `Scriptosyne.app` opens it read-only without modifying the source file.

## Portable Reader Verification

- [ ] Run `./scripts/package-portable-reader.sh` on macOS (with `dwarfsck`, `dwarfsextract`, and `djxl` on PATH) and measure the exact macOS reader package size.
- [ ] Test `dist/portable-reader/macOS/bin/scsr extract` against the physical disc on a clean PATH without `scsc` (compiler) installed.
