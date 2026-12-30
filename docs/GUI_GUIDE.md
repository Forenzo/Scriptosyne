# Scriptosyne Cross-Platform Graphical Utility

**As It Was Written** · *Store intelligently. Reconstruct faithfully.*

**Guiding Principle:** *One storage engine, several native faces.*

![Scriptosyne macOS UI preview](screenshots/scriptosyne-macos-ui.jpg)

All three platform frontends share a compact, Keka-inspired layout featuring the official Scriptosyne emblem (`assets/brand/scriptosyne-emblem-master.png`, native `Scriptosyne.icns`, `Scriptosyne.ico`, and freedesktop `hicolor` PNG icons), communicating exclusively with the shared Rust engine (`scs --workspace <DIR> gui-engine`) via the versioned JSON-RPC v1.1 stdio protocol ([ENGINE_PROTOCOL.md](ENGINE_PROTOCOL.md)). No compression, allocation, deduplication, or optical recording logic is duplicated in any frontend.

---

## Platform Frontends & Packaging

| Platform | Toolkit | File Manager Integration | `.scs` Double-Click | Build & Package Script |
| --- | --- | --- | --- | --- |
| **macOS** (ARM64, M2, macOS 27 — priority) | Native SwiftUI + AppKit (`gui/macos/`) | Finder via `macFUSE` (`scs mount`) + native Extract fallback | `Info.plist` UTI (`org.scriptosyne.archive`) | `./scripts/package-macos-app.sh` -> `dist/Scriptosyne.app` |
| **Linux** (X11 / Wayland) | Native FLTK 1.3/1.4 (`gui/linux-fltk/`) | Dolphin / default file manager via `FUSE` (`xdg-open`) + Extract fallback | `scriptosyne.desktop` + `scriptosyne-mime.xml` | `./scripts/package-linux-gui.sh [--static]` -> `dist/linux/` |
| **Windows** | Native Win32 API (`gui/windows-win32/`) | Explorer via `WinFsp` + Extract fallback | `register-scs.reg` | `.\scripts\package-windows-gui.ps1` -> `dist\windows\` |

Zero Electron, Qt, GTK, .NET, embedded browsers, or mandatory background services.

---

## Resource & Footprint Measurements

Measured on Linux x86_64 via `python3 benchmarks/measure_footprint.py`:

| Component | Measured Value | Notes |
| --- | ---: | --- |
| `scsc` (release, stripped, LTO) | **389.7 KiB** (399,064 B) | Zero Cargo deps; links only `libc`, `libm`, `libgcc_s` |
| `scsr` (portable reader) | **452.7 KiB** (463,600 B) | Accompanies archives on optical media |
| `scs` (full engine + CLI + RPC) | **1,052.2 KiB** (1,077,480 B) | Writable overlay + rings + optimizer + `gui-engine` |
| Engine startup + `hello`/`shutdown` RPC | **2.84 ms** min / **3.88 ms** avg | Near-instantaneous; resources released immediately after command |
| Engine peak RSS (during RPC) | **10.88 MiB** | Zero idle memory between commands |

### Static Linking Investigation for FLTK (Linux)

- **Dynamic FLTK (`./scripts/package-linux-gui.sh`)**: Frontend binary is typically **~55–90 KiB**, relying on the distro's `libfltk.so` + X11/Wayland libs. Best for distro packages and minimal disk footprint.
- **Static FLTK (`./scripts/package-linux-gui.sh --static`)**: Statically links `libfltk.a` into `scriptosyne-gui` (typically **~650–900 KiB**, still under the 1 MB target while only dynamically linking ubiquitous `libX11`/`libXft`/`libwayland-client`/`libc`). Best for portable single-folder tarballs across Linux distributions.

---

## Validation Status Matrix

- **Implemented & Automated-Tested (19/19 tests passing)**:
  - Versioned `v1.0` JSON-RPC engine (`scs gui-engine`), progress event streaming, safe cancellation (refused mid-burn), explicit recording confirmation gate, uncommitted-change eject warning, non-FUSE archive extraction, integrity verification, and recovery (`tests/gui_engine_rpc.rs`).
- **Implemented & Ready for Native Compilation / Platform Testing**:
  - `gui/macos/` (SwiftUI/AppKit + `Scriptosyne.app` packager + `.scs` UTI).
  - `gui/linux-fltk/` (FLTK + XDG `.desktop`/MIME + dynamic/static packager).
  - `gui/windows-win32/` (Native Win32 + `.scs` registry + PowerShell packager).
- **Awaiting Physical Hardware Validation (Mayor's M2 · macOS 27 · LG GP57EB40 · 8 cm DVD-RW)**:
  - Compiling and launching `dist/Scriptosyne.app` on M2 macOS 27 (`./scripts/package-macos-app.sh`).
  - Testing drag-and-drop, `.scs` Finder double-click, macFUSE Finder mount, and live 8 cm DVD-RW recording & readback verification through the GUI.
  - Measuring native macOS `.app`, Linux FLTK (dynamic vs `--static`), and Windows Win32 executable sizes and idle RSS on their respective target OSes via `benchmarks/measure_footprint.py`.
