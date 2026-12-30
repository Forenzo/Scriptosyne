# Scriptosyne

<p align="center">
  <img src="assets/brand/scriptosyne-emblem-512.png" alt="Scriptosyne — As It Was Written" width="240" />
</p>

**As It Was Written** — Adaptive Computational Storage Engine

*Store intelligently. Reconstruct faithfully.*

Scriptosyne is an experimental offline storage architecture targeting lossless capacity amplification, access acceleration and media longevity. Its initial research platform is **8 cm 1.46 GB DVD-RW** (targeted on **Apple Silicon M2, macOS 27, LG GP57EB40**, while preserving full **Linux compatibility**); the engine is intended to be medium-independent.

## v0.3.0-alpha.1 · Native Optical Media Integration (Hardware-Validated Baseline)

Physical hardware validation completed on **Apple MacBook Air M2, macOS 27, LG HL-DT-ST DVDRAM GP57EB40 (firmware RF01), 8 cm DVD-RW v2 (CMCW02, 716,192 sectors = 1,466,761,216 bytes)** with bit-perfect Generation 2 SHA-256 verification (`6f315c7d7fa64be7d397068f888b3f61d7cc5ec3cce9bc67d54d6c1762c81de8`). See [docs/HARDWARE_VALIDATION_REPORT.md](docs/HARDWARE_VALIDATION_REPORT.md).

New in **v0.3.0-alpha.1** (25/25 automated tests passing, zero Cargo dependencies, `--locked --offline`):
- **Native physical disc discovery & Open Archive/Disc (`src/discovery.rs`, `scs discover`, `scs open`)**: Detects inserted Scriptosyne media by validated `SCRIPTOSYNE/disc.scs` manifest (never volume name alone), distinguishes physical optical discs / mounted images / standalone `.scs` / workspaces, and opens archives read-only without copying or modifying sources.
- **Direct read-only Finder mounting & bounded LRU cache (`src/archive_reader.rs`, `scs mount-ro`, `fuse/scs_fuse.c`)**: Mounts physical optical archives directly read-only with on-demand reconstruction, seekable Quick Look/thumbnail reads, concurrent-read safety, bounded LRU cache eviction (default 64 MiB), and explicit unexpected media removal detection.
- **Centralized JPEG XL reconstruction (`src/jxl.rs`)**: Decodes via private `.jpg`-suffixed temp files with stderr capture, SHA-256 verification, and atomic publication to any arbitrary (including extensionless) destination path.
- **Accurate optical capacity & AppleDouble metadata policies (`src/capacity.rs`, `src/metadata.rs`)**: Distinguishes physical DVD-RW capacity (`1,466,761,216 B`) from finalized UDF `0 B` free space, and adds `Preserve` (default) / `Normalize` / `ExcludeDisposable` policies that never silently drop non-empty resource forks.
- **Coordinated ejection, explicit simulation isolation & portable reader (`src/engine_rpc.rs`, `scripts/package-portable-reader.sh`, [docs/PORTABLE_READER.md](docs/PORTABLE_READER.md), [docs/MANUAL_MACOS_CHECKLIST_V03.md](docs/MANUAL_MACOS_CHECKLIST_V03.md))**.

Measured v0.3.0-alpha.1 performance (Linux x86_64, `benchmarks/measure_v03_perf.py`): `scsc` **389.7 KiB**, `scsr` **459.6 KiB**, `scs` **1,133.9 KiB**, engine startup **4.39 ms**, archive open **10.12 ms**, first reconstructed file + 2 cached seeks **23.12 ms**, peak active RSS **11.50 MiB**.

## v0.2.0-alpha.1 · Writable macOS & Linux Optical Storage Milestone

Scriptosyne extends the v0.1 read-only DwarFS compiler/reader with a genuinely usable, bit-perfect writable optical storage system with **zero external Cargo dependencies** (`cargo build --release --locked --offline`):

- **Persistent writable staging layer (`src/overlay.rs`)**:
  - Writable overlay above immutable Scriptosyne v2 archives with a write-ahead log (`journal.jsonl`) and atomic state persistence across application restarts and system reboots.
  - Supports creating, editing (single-file copy-on-write without extracting the archive), creating folders, renaming/moving (metadata-only for unmodified base files), deleting (tombstones), and importing entire directory trees.
  - Persistent `disc_id` identity guard prevents pending changes from ever being committed to the wrong physical disc.
- **Automatic & manual file organization (`src/classify.rs`)**:
  - Three import modes: `auto` (`Photographs`, `Documents`, `Software`, `Music`, `Videos`, `Other`), `preserve` (original directory tree), and `manual` (user-selected folder).
  - Detects file types using magic byte signatures first, then file extensions.
  - Never silently overwrites conflicting filenames (`name (2).ext`, preserving stem, extension, and bytes) and never relocates manually placed files.
  - Keeps visible directory organization completely independent of physical storage allocation and compression methods.
- **Compression & global exact deduplication (`src/manifest.rs`, `src/jxl.rs`)**:
  - DwarFS general-purpose compression (`zstd:level=11`) for compressible data.
  - Reversible JPEG XL transcoding (`cjxl --lossless_jpeg=1` / `djxl`) with strict bit-perfect SHA-256 round-trip verification (automatically falls back to direct storage if `cjxl`/`djxl` are absent or output is not smaller).
  - Direct storage (`incompressible::null`) for already-compressed / high-entropy files.
  - Global exact SHA-256 deduplication across all storage methods, reusing existing encoded objects from prior generations instead of recompressing unchanged files.
- **Writable Finder integration & CLI equivalents (`fuse/scs_fuse.c`, `src/fuse_worker.rs`, `src/bin/scs.rs`)**:
  - Native macFUSE (and Linux libfuse2) writable filesystem backed by the persistent overlay (`scs mount`).
  - Complete CLI equivalents (`scs ls`, `stat`, `cat`, `write`, `mkdir`, `mv`, `rm`, `import`, `status`, `capacity`, `commit`, `recover`, `eject`) with zero dependence on macFUSE.
  - Separate FSKit evaluation in [docs/FSKIT_INVESTIGATION.md](docs/FSKIT_INVESTIGATION.md).
- **Incremental optical recording & adaptive logical rings (`src/optical/mmc.rs`, `src/optical/block_device.rs`, `src/optical/rings.rs`)**:
  - Dedicated incremental optical recording engine targeting DVD-RW Restricted Overwrite mode (32 KiB / 16-sector ECC block alignment), with write coalescing, unchanged-sector preservation, readback verification, double-buffered A/B superblocks, and automatic fallback to safe full-disc rewriting.
  - Dynamically sized logical rings (`metadata`, `general_compressed`, `jpeg_xl`, `direct`) acquiring noncontiguous extents from shared unallocated capacity without relocating neighboring rings, with refcounted global deduplication across rings, dynamic growth/contraction, deferred epoch reclamation, fragmentation tracking, and cost-aware compaction gating.
  - Non-destructive optical drive capability probe (`scs drive-probe`) and MMC-5/6 CDB builders ready for macOS IOKit `SCSITaskDeviceInterface` / Linux `SG_IO`.
- **Lightweight statistical adaptive optimization (`src/optimizer.rs`)**:
  - Tracks file access frequency, modification frequency, per-type compression effectiveness, physical write ops, write amplification, fragmentation, read latency, and dedup hit rate with zero AI/ML dependencies.
  - Routes hot-read files to the inner low-seek zone, isolates hot-write files in the outer mutable zone, and adapts compression decisions while always preserving bit-perfect reconstruction.
- **Safe 9-step full-disc commit, recovery & capacity reporting (`src/optical/`, `src/capacity.rs`)**:
  - Safe full-disc rewriting backend (`MacOsDrutilBackend`, `LinuxOpticalBackend`, `SimulatedOpticalBackend`) remains fully operational as the default compatibility fallback.
  - Preserves a verified local recovery image before erasing/rewriting existing media, requires explicit recording confirmation, blocks unsafe ejection during burns, warns on uncommitted changes before ordinary ejection, and clears pending changes only after readback verification.
  - Capacity reporting clearly distinguishes **[MEASURED]** committed archive consumption from **[ESTIMATED]** pending commit sizes.

- **Lightweight cross-platform graphical utility (`gui/`, `src/engine_rpc.rs`)**:
  - Compact, Keka-inspired native frontends sharing one Rust storage engine over a versioned JSON-RPC v1.0 stdio protocol ([docs/ENGINE_PROTOCOL.md](docs/ENGINE_PROTOCOL.md)):
    - **macOS** (`gui/macos/`): Native SwiftUI/AppKit packaged as `Scriptosyne.app` (`./scripts/package-macos-app.sh`).
    - **Linux** (`gui/linux-fltk/`): Native FLTK (X11/Wayland, dynamic or `--static` via `./scripts/package-linux-gui.sh`) with XDG `.desktop`/`.scs` MIME integration.
    - **Windows** (`gui/windows-win32/`): Native Win32 controls (`.\scripts\package-windows-gui.ps1`) with `.scs` Explorer association and optional WinFsp mounting.
  - See [docs/GUI_GUIDE.md](docs/GUI_GUIDE.md) for UI preview, measured resource footprint, and validation status.

### Implementation Status Matrix

| Capability | Status |
| --- | --- |
| Persistent overlay, WAL, disc identity guard, 3-mode auto-organization | **Implemented & verified** |
| Global dedup, DwarFS, verified JXL transcoding, direct storage, capacity report | **Implemented & verified** |
| Safe 9-step full-disc commit, recovery image, eject guard | **Implemented & verified** (simulated media); **awaiting hardware burn test** on M2 / LG GP57EB40 |
| Incremental DVD-RW Restricted Overwrite, write coalescer, adaptive rings, A/B superblocks, statistical optimizer | **Complete software path implemented & validated** on `SimulatedOpticalBlockDevice` (17/17 tests passing) |
| Direct physical MMC/SCSI passthrough (`IOKit SCSITaskDeviceInterface`) & macFUSE Finder mount on macOS 27 | **Non-destructive probe & CDB builders ready; physical passthrough & Finder mount awaiting Mayor's M2 / LG GP57EB40 / 8 cm DVD-RW hardware validation** |

### Quick start (macOS ARM64 & Linux)

```sh
# macOS (Apple Silicon ARM64):
./scripts/install-macos.sh

# Linux:
./scripts/install-linux.sh

export PATH="$PWD/target/release:$PATH"

# Initialize a writable 8 cm 1.46 GB DVD-RW volume
scs --workspace ./my-disc init --label "Photos_8cm" --media dvd-rw-8cm

# Import files with automatic organization
scs --workspace ./my-disc import --mode auto ./incoming

# Inspect capacity (measured vs. estimated)
scs --workspace ./my-disc capacity

# Commit safely (use --backend macos on macOS, --backend linux on Linux, or --backend sim for virtual media)
scs --workspace ./my-disc commit --backend sim --device ./virtual-dvd.img --confirm-record
```

See [docs/MACOS_GUIDE.md](docs/MACOS_GUIDE.md) for full Apple Silicon M2 / macOS 27 / LG GP57EB40 workflows and the physical hardware testing checklist.

## v0.1.0-alpha.1 · Direct compiler and reader (preserved)

The original direct compiler (`scsc`) and reader (`scsr`) remain 100% compatible. `scsr` now transparently inspects and extracts both v0.1 raw DwarFS `.scs` images and v2 Scriptosyne `.scs` archives:

```sh
cargo build --release --locked --offline
export PATH="$PWD/target/release:$PATH"
mkdir example
printf 'Christmas Eve\n' > example/note.txt
scsc example archive.scs
scsr check archive.scs
scsr list archive.scs
scsr extract archive.scs restored
cmp example/note.txt restored/note.txt
```

## Testing & Benchmarks

Run the full automated test suite (requires DwarFS 0.15.10+ on `PATH`, zero network access):

```sh
cargo test --locked --offline
```

Tests cover:
- Original v0.1 DwarFS round-trip and fail-closed checks (`tests/roundtrip.rs`).
- Persistent writable overlay across restarts, COW single-file edits, metadata-only renames, tombstones, and `disc_id` mismatch rejection (`tests/writable_optical.rs`).
- Automatic organization (magic bytes + extensions, all 6 categories, 3 import modes, conflict resolution without overwrite, manual placement preservation).
- Global exact deduplication, direct incompressible storage, and reuse of existing encoded objects across generations.
- Capacity reporting (measured vs. estimated distinction).
- Full 9-step safe disc commit workflow, explicit confirmation gate, recovery image preservation, readback failure handling, eject safety, and **interrupted commit fault injection + recovery**.
- FUSE worker JSON-RPC protocol (`getattr`, `readdir`, `create`, `write`, `read`, `truncate`, `mkdir`, `rename`, `unlink`, `rmdir`, `statfs`).

After the release build, run `python3 benchmarks/run.py` with about 400 MiB free to reproduce the v0.1 synthetic compression benchmark.

## Principles
- Compile globally. Reconstruct locally. Update incrementally.
- Learn continuously. Rewrite sparingly. Preserve faithfully.
- Separate a lightweight reader from the optimizing compiler.
- Use deterministic, bounded reconstruction; optional ML may advise optimization but never determine correctness.

## Security goals and licensing

Future readers should bound reconstruction resources and support authenticated encryption. Never execute arbitrary reconstruction code. Project license selection remains pending. Upstream tools are installed separately and retain their own licenses.
