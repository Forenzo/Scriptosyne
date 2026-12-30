# Scriptosyne Engine Command & Event Protocol (v1.0)

**Guiding Principle:** *One storage engine, several native faces.*

All native graphical frontends (macOS SwiftUI/AppKit, Linux FLTK, Windows Win32) spawn:

```sh
scs --workspace <WORKSPACE_DIR> gui-engine
```

and exchange **newline-delimited UTF-8 JSON** over `stdin` / `stdout`. No TCP sockets, no background daemons, no HTTP servers, and no duplicated storage logic in any GUI frontend.

## Request Envelope

```json
{
  "id": 1,
  "protocol": "1.0",
  "cmd": "status",
  "params": {}
}
```

## Progress Event Envelope (Zero or More per Request)

```json
{
  "type": "event",
  "event": "progress",
  "id": 4,
  "phase": "recording",
  "percent": 60,
  "message": "Recording optical disc and verifying readback (do not eject)",
  "cancellable": false
}
```

- When `cancellable` is `true`, frontends may send `{"id":99,"cmd":"cancel"}` to stop safely at the next boundary.
- When `cancellable` is `false` (e.g., physical disc recording in progress), the engine rejects cancellation to prevent unsafe interruption and media corruption.

## Response Envelope (Exactly One per Request)

```json
{
  "type": "response",
  "protocol": "1.0",
  "id": 1,
  "ok": true,
  "data": { ... },
  "error": null
}
```

On failure, `ok` is `false` and `error` contains a stable machine-readable `code` and human-readable `message`:

```json
{
  "type": "response",
  "protocol": "1.0",
  "id": 5,
  "ok": false,
  "data": null,
  "error": {
    "code": "CONFIRMATION_REQUIRED",
    "message": "Explicit confirmation (confirm_record=true) is required before recording or erasing optical media"
  }
}
```

## Supported Commands

| Command | Key Params | Description |
| --- | --- | --- |
| `hello` | — | Engine version, protocol `1.0`, OS/arch, file manager backend, hardware drive probe |
| `init` | `label`, `media` (`dvd-rw-8cm` \| `dvd-rw-12cm`) | Initialize a new persistent writable optical volume with unique `disc_id` |
| `attach` | `archive_path` | Attach an existing `.scs` archive (including Finder/Explorer/Dolphin double-click) |
| `status` | — | Disc name, `disc_id`, media type, generation, pending changes, active transaction |
| `capacity` | — | `[MEASURED]` committed metrics + `[ESTIMATED]` pending commit metrics |
| `drive_probe` | `device?` | Non-destructive optical drive capability & recording mode probe |
| `import` | `paths[]`, `mode` (`auto`\|`preserve`\|`manual`), `dest_folder?` | Stage files/folders with live progress events and non-destructive conflict handling |
| `extract` | `archive_path`, `dest_dir` | Extract and SHA-256 verify an `.scs` archive (works without FUSE/macFUSE/WinFsp) |
| `verify` | `archive_path?` | Check block integrity and manifest of committed or specified archive |
| `commit` | `confirm_record: true`, `mode` (`auto`\|`incremental`\|`full`), `backend`, `device?`, `sim_block_device?` | Safe commit; auto-selects incremental only when hardware support is established, else full-disc fallback |
| `recover` | — | Recover from interrupted commit and verify preserved recovery image |
| `eject` | `backend`, `device?`, `force` | Safe eject (returns `UNCOMMITTED_CHANGES` if pending changes exist and `force=false`; blocks with `UNSAFE_EJECT` during burn) |
| `mount_info` | `mountpoint` | Platform mount metadata (`macFUSE`/Finder, `FUSE`/Dolphin, `WinFsp`/Explorer) |
| `cancel` | — | Request cancellation at next safe operation boundary |
| `shutdown` | — | Cleanly flush and exit releasing all resources |
