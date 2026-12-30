# Scriptosyne Portable Reader Distribution

## Objective

Allow a recipient to inspect, verify, and bit-perfectly extract a Scriptosyne optical disc **offline**, without installing the compiler (`scsc`) and without administrative privileges.

## Optical Disc Layout

```text
/
├── START_HERE.html          (offline plain-HTML guide; zero scripts, zero network)
├── README.txt               (plain-text extraction commands)
├── SCRIPTOSYNE/
│   ├── disc.scs             (verified Scriptosyne v2 archive)
│   ├── manifest.json        (disc identity, generation, entries, stats)
│   └── FORMAT.txt           (archive format summary)
└── READERS/                 (optional — omitted in minimal disc profile)
    ├── macOS/
    ├── Linux/
    └── Windows/
```

Use `DiscLayoutOptions { include_portable_readers: false, .. }` for capacity-sensitive discs where the `READERS/` directory should be omitted.

## Packaging & Measured Size

Build the portable reader package for the current host:

```sh
./scripts/package-portable-reader.sh
```

Measured on Linux x86_64 (v0.3.0-alpha.1):
- `scsr` reader binary alone (release, stripped, LTO): **459.6 KiB** (470,608 bytes)
- Package including `scsr` + `dwarfsck` + `dwarfsextract`: **~12 MiB**
- Note: `djxl` was not present on the Linux build VM, so the script explicitly warns that the package is **not self-contained** until `djxl` is bundled and tested on a clean host without separately installed DwarFS or JPEG XL utilities.

## Limitations & Security Notes

- **No automatic execution**: Scriptosyne never relies on autorun or automatic script execution.
- **macOS Gatekeeper & Code Signing**: Unsigned binaries copied from optical media will be quarantined by macOS Gatekeeper until signed and notarized with an Apple Developer ID. Recipients on macOS can verify checksums and allow execution explicitly via Finder (right-click -> Open) or System Settings -> Privacy & Security.
- **No FUSE required**: `scsr check`, `scsr list`, and `scsr extract` work without macFUSE, FUSE, or WinFsp. Optional read-only mounting (`scs mount-ro`) is available when macFUSE/FUSE is installed.
