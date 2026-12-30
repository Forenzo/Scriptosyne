# Scriptosyne macOS Guide (Apple Silicon M2 · macOS 27 · LG GP57EB40 · 8 cm DVD-RW)

## 1. Quick Installation (Native ARM64 macOS)

```sh
./scripts/install-macos.sh
export PATH="$PWD/target/release:$PATH"
```

The install script checks/installs:
- Rust toolchain (native `aarch64-apple-darwin`)
- DwarFS (`mkdwarfs`, `dwarfsck`, `dwarfsextract`)
- JPEG XL (`cjxl`, `djxl`) for reversible bit-perfect JPEG transcoding
- Optional `macFUSE` (if present, compiles `target/release/scs-mount-fuse` for writable Finder integration)

No Electron, no background daemons, and no third-party Cargo crates are required.

---

## 2. Everyday Workflow

### Initialize a new 8 cm 1.46 GB DVD-RW volume
```sh
scs --workspace ~/ScriptosyneDisc1 init --label "Archive_8cm_01" --media dvd-rw-8cm
```

### Import files with automatic organization, preserved tree, or manual folder
```sh
# Automatic organization (Photographs, Documents, Software, Music, Videos, Other)
scs --workspace ~/ScriptosyneDisc1 import --mode auto ~/Downloads/trip-photos

# Preserve original directory hierarchy
scs --workspace ~/ScriptosyneDisc1 import --mode preserve ~/Projects/notes

# Import into a manually chosen folder
scs --workspace ~/ScriptosyneDisc1 import --mode manual --dest "Tax/2026" ~/Documents/receipts
```

### Everyday CLI operations (no macFUSE required)
```sh
scs --workspace ~/ScriptosyneDisc1 ls
scs --workspace ~/ScriptosyneDisc1 ls Photographs
scs --workspace ~/ScriptosyneDisc1 mkdir "Projects/Drafts"
scs --workspace ~/ScriptosyneDisc1 write "Projects/Drafts/todo.txt" ./todo.txt
scs --workspace ~/ScriptosyneDisc1 mv "Projects/Drafts/todo.txt" "Projects/todo.txt"
scs --workspace ~/ScriptosyneDisc1 rm "Other/temp.bin"
scs --workspace ~/ScriptosyneDisc1 status
```

### Writable Finder Integration (macFUSE)
```sh
mkdir -p ~/mnt/scriptosyne
scs --workspace ~/ScriptosyneDisc1 mount ~/mnt/scriptosyne
# Open ~/mnt/scriptosyne in Finder to drag/drop, edit, rename, and delete files.
# Unmount when done:
umount ~/mnt/scriptosyne
```

### Capacity Reporting (Measured vs. Estimated)
```sh
scs --workspace ~/ScriptosyneDisc1 capacity
scs --workspace ~/ScriptosyneDisc1 capacity --json
```

### Safe 9-Step Commit to 8 cm DVD-RW (LG GP57EB40)
```sh
# Interactive confirmation (prints capacity report and requires typing 'RECORD <disc_id>'):
scs --workspace ~/ScriptosyneDisc1 commit --backend macos

# Or explicit non-interactive confirmation:
scs --workspace ~/ScriptosyneDisc1 commit --backend macos --confirm-record
```

### Interrupted Commit Recovery & Safe Ejection
```sh
# If power or USB was disconnected mid-commit:
scs --workspace ~/ScriptosyneDisc1 recover

# Safe eject (refuses if uncommitted changes exist unless --force; always blocks during burn):
scs --workspace ~/ScriptosyneDisc1 eject --backend macos
```

---

## 3. Physical Hardware Testing Checklist (Requires Mayor's M2 / LG GP57EB40 / 8 cm DVD-RW)

Because this development environment runs on Linux without an attached Apple Silicon Mac or physical optical drive, the following items are verified in software/simulation here and require **physical hardware validation** on the target setup:

1. **Native ARM64 build & macFUSE compilation on macOS 27**:
   - Run `./scripts/install-macos.sh` on M2 macOS 27.
   - Verify `target/release/scsc`, `target/release/scsr`, `target/release/scs`, and `target/release/scs-mount-fuse` are `arm64` Mach-O binaries (`file target/release/scs*`).
2. **Finder writable mount behavior**:
   - Mount with `scs mount ~/mnt/scriptosyne`.
   - Test drag-and-drop copy, TextEdit save, rename, folder creation, and Move to Trash in Finder.
   - Confirm macOS Finder metadata files (`.DS_Store`, `._*`) do not cause errors and check whether `noappledouble` mount option is preferred.
3. **LG GP57EB40 USB-C power & `drutil` burn/verify cycle**:
   - Insert an 8 cm 1.46 GB DVD-RW in the LG GP57EB40.
   - Run `drutil status` to verify macOS recognizes the drive and 8 cm DVD-RW media.
   - Run `scs commit --backend macos` and verify:
     - `hdiutil makehybrid -udf -iso -joliet` produces a standard mountable disc image.
     - `drutil burn -erase -verify -noeject` completes cleanly and verifies the disc.
     - Re-inserting the burned 8 cm DVD-RW mounts in Finder and `scsr extract /Volumes/<LABEL>/SCRIPTOSYNE/disc.scs restored` matches all original SHA-256 hashes bit-for-bit.
4. **Wrong-disc guard & reboot persistence**:
   - Stage changes, reboot macOS, run `scs status` to verify pending changes survive reboot.
   - Insert a different Scriptosyne disc and verify `scs attach` / `scs commit` refuses on `disc_id` mismatch.
5. **macOS 27 FSKit readiness**:
   - Optionally check `pluginkit -m -p com.apple.fskit.fsmodule` on macOS 27 to confirm FSKit availability for Phase 2.
