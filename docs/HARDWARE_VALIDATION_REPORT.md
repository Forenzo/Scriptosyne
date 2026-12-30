# Scriptosyne Hardware Validation Report (v0.2 Baseline -> v0.3)

## Test Environment

| Component | Verified Specification |
| --- | --- |
| Computer | Apple MacBook Air M2 (ARM64) |
| Operating System | macOS 27 |
| Optical Drive | LG `HL-DT-ST DVDRAM GP57EB40`, firmware `RF01`, USB (independently confirmed non-virtual external USB DVD-RW) |
| Physical Medium | 8 cm DVD-RW v2, Media ID `CMCW02` |
| Recording Speed | 2× (`hdiutil burn -speed 2 -verifyburn`) |
| Physical Capacity | **716,192 sectors × 2,048 bytes = 1,466,761,216 bytes** |
| External Tools | DwarFS 0.15.10, JPEG XL 0.13.0, macFUSE 5.5.0 |

## Validated End-to-End Capabilities

- Native SwiftUI/AppKit application (`Scriptosyne.app`).
- Automatic file classification (`Photographs`, `Documents`, etc.).
- Reversible JPEG XL transcoding and exact bit-perfect reconstruction.
- Writable Finder integration through macFUSE 5.5.0.
- Persistent staging across operations.
- Generation 1 and Generation 2 simulated commits.
- Compressed object reuse across generations (2 reused, 3 newly encoded).
- Local recovery archive preservation before rewriting.
- UDF/ISO 9660 hybrid image generation (`hdiutil makehybrid -udf -iso -joliet`).
- Physical recording onto 8 cm DVD-RW via `hdiutil burn -speed 2 -verifyburn`.
- Native macOS UDF mounting of the burned physical disc.
- Scriptosyne integrity verification directly from the physical optical disc.
- Independent extraction from the physical disc and manual opening of reconstructed photographs and DOCX documents.

## Generation 2 Physical Recording Measurements

| Metric | Measured Value |
| --- | ---: |
| Archive (`SCRIPTOSYNE/disc.scs`) | 3,522,273 bytes |
| UDF/ISO 9660 hybrid image | 4,632,576 bytes |
| Compression peak RAM (DwarFS) | 12.94 MiB |
| Objects | 2 reused, 3 newly encoded |
| Recorded disk size (`diskutil info`) | 4,653,056 bytes |
| Mounted UDF filesystem capacity | 3,549,184 bytes (0 bytes free — finalized read-only UDF) |
| Physical & Local Archive SHA-256 | `6f315c7d7fa64be7d397068f888b3f61d7cc5ec3cce9bc67d54d6c1762c81de8` |

## Hardware-Discovered Issues Resolved Upstream in v0.3.0-alpha.1

1. **Homebrew DwarFS tap**: Removed obsolete `brew tap mhx/dwarfs`; DwarFS is installed directly via `brew install dwarfs` (`scripts/install-macos.sh`).
2. **SwiftUI `@State` macro compatibility**: Moved `isDropTargeted` into `ScriptosyneViewModel` as `@Published var isDropTargeted = false` (`gui/macos/Sources/ScriptosyneApp.swift`), removing all `@State` macro usage.
3. **macFUSE compilation**: Added `-D_FILE_OFFSET_BITS=64` alongside `-DFUSE_USE_VERSION=26` (`scripts/install-macos.sh`, `scripts/install-linux.sh`).
4. **Centralized JPEG XL reconstruction**: Refactored `decode_jxl_verified` (`src/jxl.rs`) to decode to a private `.jpg`-suffixed temporary file, capture `djxl` stderr, verify exact SHA-256, and atomically publish to any arbitrary (including extensionless) destination path.
5. **Finalized UDF vs. Physical Capacity Discrepancy**: Added `PhysicalMediaObservation` (`src/capacity.rs`) so a finalized read-only UDF reporting `0 bytes free` is never misinterpreted as an exhausted rewritable DVD-RW (`1,466,761,216 bytes` physical capacity).
6. **AppleDouble Sidecars (`._*`)**: Added `src/metadata.rs` with configurable `Preserve` (default), `Normalize`, and `ExcludeDisposable` policies that never silently discard non-empty resource forks.
