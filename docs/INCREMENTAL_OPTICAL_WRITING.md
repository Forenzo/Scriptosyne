# Incremental Optical Writing Research (DVD-RW Restricted Overwrite)

Target hardware: **Apple Silicon M2, macOS 27, LG GP57EB40 (USB 2.0 external DVD-RW), 8 cm 1.46 GB DVD-RW**.

> **Safety Note:** In the current milestone, Scriptosyne performs **safe full-disc rewriting** through standard OS tools (`hdiutil` + `drutil` on macOS; `xorriso`/`growisofs` on Linux) and **never issues experimental destructive MMC/SCSI commands against physical media**. The storage engine is cleanly separated from `RecordingBackend` (`src/optical/mod.rs`) and `src/optical/incremental.rs` provides ECC-aligned extent allocation primitives ready for future incremental writing.

---

## 1. DVD-RW Restricted Overwrite Mode

DVD-RW supports two recording modes defined by **MMC-3 / MMC-4 / MMC-5 / MMC-6**:

- **Sequential Recording Mode** (Profile `0x0014`): Behaves like DVD-R; requires erasing/blanking before rewriting. Used by default `drutil burn -erase`.
- **Restricted Overwrite Mode** (Profile `0x0013`): Formats the disc once into a single continuous track of 32 KiB ECC blocks. Once formatted, any 32 KiB ECC block can be overwritten randomly without erasing the whole disc, subject to **16-sector (32 KiB) alignment** and **linking/ECC rules**.

### Formatting into Restricted Overwrite Mode

- Command: `FORMAT UNIT` (`0x04`) with Format Code `0x13` (DVD-RW Quick Grow / Restricted Overwrite) or `0x14` (Quick Add Session / Restricted Overwrite) / `0x15` (Quick Format to Restricted Overwrite).
- On 8 cm 1.46 GB DVD-RW (single-sided, single-layer):
  - Logical sector size: **2,048 bytes**
  - ECC block size: **16 sectors = 32,768 bytes (32 KiB)**
  - Nominal capacity: **714,544 sectors = 44,659 ECC blocks = 1,463,386,112 bytes (~1.36 GiB)**

## 2. MMC / SCSI Recording Commands

A future `IncrementalOpticalBackend` will use the following standard MMC/SCSI CDBs:

| Command | Opcode | Purpose |
| --- | --- | --- |
| `INQUIRY` | `0x12` | Identify drive vendor/model (e.g. `HL-DT-ST DVDRAM GP57EB40`) |
| `TEST UNIT READY` | `0x00` | Check media readiness and poll background format completion |
| `GET CONFIGURATION` | `0x46` | Query active profile (`0x0013` Restricted Overwrite vs `0x0014` Sequential) and Feature `0x002C` (Rigid Restricted Overwrite) |
| `READ DISC INFORMATION` | `0x51` | Determine disc status (empty/incomplete/complete), last session, and OPC status |
| `READ TRACK INFORMATION` | `0x52` | Read track start LBA, track size, and Next Writable Address (NWA) |
| `PREVENT ALLOW MEDIUM REMOVAL` | `0x1E` | Hardware-lock the tray during active writes to prevent unsafe ejection |
| `FORMAT UNIT` | `0x04` | Transition a blank/sequential DVD-RW into Restricted Overwrite mode (one-time per disc) |
| `WRITE (10)` / `WRITE (12)` | `0x2A` / `0xAA` | Write ECC-aligned extents (LBA % 16 == 0, transfer length % 16 == 0) |
| `SYNCHRONIZE CACHE` | `0x35` | Flush drive write buffer to phase-change media before updating superblock |
| `VERIFY (10)` / `READ (10)` | `0x2F` / `0x28` | Read back written sectors and verify SHA-256 checksums |

## 3. macOS Optical Drive Access (Apple Silicon / macOS 27 / LG GP57EB40)

On macOS, direct MMC/SCSI access requires coordinating three subsystems:

1. **DiskArbitration (`DADiskClaim` / `DADiskUnmount`)**:
   - Before opening an exclusive SCSI task interface, DiskArbitration must unmount any mounted filesystem on the optical disc and claim the disk (`kDADiskClaimOptionDefault`) so Finder does not interfere.
2. **IOKit `SCSITaskDeviceInterface`**:
   - Match `IOServiceMatching("IOSCSIPeripheralDeviceType05")` (MMC optical devices) or traverse from the `IODVDMedia` BSD node (`/dev/rdiskN`) up to the `IOSCSIPeripheralDeviceNub`.
   - Call `ObtainExclusiveAccess()` on `SCSITaskDeviceInterface`, construct `SCSITaskInterface` objects, set CDB + SG scatter-gather buffer + direction + timeout, and call `ExecuteTaskSync()`.
3. **LG GP57EB40 & macOS 27 Specific Considerations**:
   - The LG GP57EB40 uses a USB 2.0 mass-storage-to-ATAPI bridge. It reliably supports MMC-5/6 Restricted Overwrite on 8 cm and 12 cm DVD-RW, but benefits from:
     - Conservative transfer chunks (e.g., 1–4 ECC blocks = 32–128 KiB per `WRITE (10)` command) to avoid USB bridge timeouts.
     - Explicit `SYNCHRONIZE CACHE` after every extent group and before any superblock update.
     - Checking USB power stability (Apple Silicon M2 USB-C ports via a passive USB-C-to-USB-A adapter or powered hub; insufficient bus power causes mid-burn `CHECK CONDITION` sense `0x03/0x0C` Write Error).
   - **Privileges / SIP**: Exclusive `SCSITaskDeviceInterface` access works from an unsandboxed CLI running with appropriate disk permissions (or `sudo`), without disabling SIP.

## 4. Recording Block Alignment

- **Hard invariant**: Every physical write MUST satisfy `start_lba % 16 == 0` and `sector_count % 16 == 0` (32 KiB ECC boundaries).
- Writing a misaligned 2 KiB sector forces the drive firmware to perform an internal read-modify-write of the entire 32 KiB ECC block, increasing wear and risk of silent firmware rejection (`0x05/0x21/0x02` Invalid Address for Write).
- Implemented in `src/optical/incremental.rs` via `bytes_to_aligned_sectors()` and `SectorExtent::is_ecc_aligned()`.

## 5. Logical Extent Allocation

- Fixed layout on 8 cm DVD-RW:
  - **LBA 0..15** (0–32 KiB): Compatibility / UDF anchor or Scriptosyne boot header.
  - **LBA 16..31** (32–64 KiB): **Superblock Slot A** (1 ECC block).
  - **LBA 32..47** (64–96 KiB): **Superblock Slot B** (1 ECC block).
  - **LBA 48..63** (96–128 KiB): Reserved for future wear-leveling bitmap / bad-sector map.
  - **LBA 64..714,543**: Content-addressed **Object Extents** and **Manifest Extents**, all 16-sector ECC aligned.
- Each unique encoded object (`dwarfs` pack segment, `.jxl` blob, or `.raw` direct blob) is allocated an immutable ECC-aligned extent via `ExtentAllocator` (`src/optical/incremental.rs`).
- Unchanged objects remain at their existing LBAs across commits — zero rewrite amplification!

## 6. Transactional Metadata Updates (Crash-Safe A/B Superblocks)

Every incremental commit follows a strict 4-step copy-on-write ordering:

1. Write all **new** object extents into free ECC-aligned LBAs.
2. Write the **new manifest** (referencing old + new object extents) into a free ECC-aligned extent.
3. Issue `SYNCHRONIZE CACHE` and read-verify the new extents + new manifest SHA-256.
4. Write the **inactive Superblock Slot** (`A` if `B` is active, `B` if `A` is active) with `generation = prev + 1`, the new manifest extent LBA/length, and its SHA-256 + CRC32C, then issue `SYNCHRONIZE CACHE` and verify the superblock.

If power fails or the USB cable is pulled at steps 1–3, the previously active superblock slot still points to a 100% intact previous generation. If power fails during step 4, the corrupt alternate slot fails checksum validation and the reader falls back to the intact previous slot.

## 7. Reclaiming Unused Sectors & Wear Management

- DVD-RW phase-change media is typically rated for ~1,000 overwrite cycles per physical ECC block.
- **Deferred epoch reclamation** (`ExtentAllocator::defer_free` + `reclaim_committed`):
  - Extents freed in generation `g` are **never** overwritten during generation `g`'s commit; they only become eligible for reuse after generation `g + 1`'s superblock is durably committed.
- **Wear-aware rotation**:
  - Rather than always allocating from LBA 64 (which would wear out the inner radius first), a production incremental allocator should advance a circular roving write pointer across free extents so wear spreads evenly across the 8 cm disc before wrapping.
- **Compaction**:
  - Only trigger full-disc compaction when free contiguous extents are too fragmented for an incoming object or when dead space exceeds a configurable threshold (e.g. >35% of disc capacity).
