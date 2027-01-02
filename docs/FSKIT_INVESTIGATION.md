# FSKit Investigation for Scriptosyne (macOS 15–27, Apple Silicon)

## Summary

Scriptosyne ships its initial writable Finder integration on **macFUSE** (`fuse/scs_fuse.c` + `scs fuse-worker`) so that ordinary read/write Finder workflows work today without delaying the milestone, alongside full CLI equivalents (`scs`) that require no filesystem extension at all.

This document evaluates **Apple FSKit** as the long-term, kernel-extension-free replacement for macFUSE on Apple Silicon (M2, macOS 27).

## Why FSKit Matters on Apple Silicon

- **macFUSE** still relies on a third-party kernel extension (or FSKit backend in newer macFUSE builds) that requires Reduced Security in Startup Security Utility on Apple Silicon Macs.
- **FSKit** runs filesystems entirely in user space as signed macOS App Extensions (`com.apple.fskit.fsmodule`), managed by `fskitd` and `diskarbitrationd`, with no kernel extension and no Reduced Security requirement.

## Relevant FSKit Architecture

1. **Extension Packaging**:
   - An FSKit module must be embedded inside a host macOS `.app` bundle (e.g., `ScriptosyneMount.app/Contents/Extensions/ScriptosyneFS.appex`) with `EXAppExtensionAttributes` (`EXExtensionPointIdentifier = com.apple.fskit.fsmodule`).
   - Requires Apple Developer code signing and FSKit entitlements (`com.apple.developer.fskit.fsmodule`) for user-enabled System Settings -> Login Items & Extensions activation.
2. **Protocol Surface**:
   - `FSUnaryFileSystem` (for block/file-backed volumes such as an `.scs` image or optical block device) or `FSFileSystem` (for multi-volume/generic resources).
   - `FSVolume` + `FSVolumeOperations` (`mount`, `unmount`, `lookupItem`, `enumerateDirectory`, `createItem`, `removeItem`, `renameItem`, `getAttributes`, `setAttributes`).
   - `FSVolumeReadWriteOperations` (`read`, `write`) for writable overlay I/O.
3. **Mapping to Scriptosyne**:
   - Scriptosyne's `Overlay` + `fuse_worker` JSON-RPC boundary already separates POSIX filesystem semantics (`getattr`, `readdir`, `read`, `write`, `create`, `truncate`, `mkdir`, `unlink`, `rmdir`, `rename`, `statfs`) from the underlying storage engine.
   - A future Swift FSKit `.appex` can either link `libscriptosyne.a` via a small C FFI header or speak the exact same IPC protocol to the Rust engine.

## Current Limitations & Why macFUSE Ships First

1. **App Bundle & Code-Signing Overhead**: FSKit requires an `.app` + `.appex` Xcode/Swift bundle and Apple signing entitlements, whereas Scriptosyne prioritizes minimal dependencies and CLI-first reproducibility.
2. **Resource Model**: Early FSKit releases focused on `FSBlockDeviceResource` (block devices attached by DiskArbitration). Virtual overlay filesystems that combine an optical disc with a persistent APFS staging directory fit macFUSE cleanly today, while FSKit's non-block/generic resource support (`FSGenericURLResource` / `FSPathURLResource`) continues evolving across macOS 15–27.
3. **Optical Media Integration**: On macOS, DiskArbitration automatically mounts UDF/ISO 9660 discs via Apple's built-in UDF/ISO drivers; intercepting raw optical media directly in FSKit requires careful probe-priority coordination so Finder does not double-mount the disc.

## Recommended Migration Path

1. **Phase 1 (Current Milestone)**: Ship `scs-mount-fuse` (macFUSE) + complete `scs` CLI equivalents. Validate Finder copy/edit/rename/delete workflows on M2 / macOS 27.
2. **Phase 2 (Prototype)**: Build a minimal Swift `FSUnaryFileSystem` `.appex` backed by `libscriptosyne` C FFI, tested locally with a Personal Team signing profile on macOS 27.
3. **Phase 3 (Production)**: Ship a signed minimal mount helper app alongside the CLI, keeping `scs` CLI and Linux FUSE compatibility untouched.
