# Scriptosyne

![Scriptosyne official symbol](assets/logo.svg)

**Adaptive Computational Storage Engine**

*Store intelligently. Reconstruct faithfully.*

Scriptosyne is an experimental offline storage architecture targeting lossless capacity amplification, access acceleration and media longevity. Its initial research platform is 8 cm DVD-RW; the engine is intended to be medium-independent.


## v0.1.0-alpha.1 · Linux prototype

The first experiment asks how much space a collection of near-identical snapshots can save while remaining exactly recoverable. Two small Rust commands drive the existing DwarFS tools offline. An `.scs` image is an ordinary DwarFS image in this version. All compression gains come from DwarFS.

Install Rust 1.85+ and put the [DwarFS 0.15.10 tools](https://github.com/mhx/dwarfs/releases/tag/v0.15.10) on PATH. No Cargo dependencies or network access are needed once installed.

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

**Compiler.** Keep the input directory unchanged. Use regular files and directories only. The compiler rejects symlinks and special files. It builds beside the destination, checks block integrity, restores a temporary copy and compares names, types and bytes before publishing by hard link. Reserve space for both the image and the full restore on a local filesystem supporting hard links. Choose a new output path outside the source. Interrupted builds can leave a private `.scsc-PID` directory.

**Reader.** On another Linux computer with a compatible architecture and C library, take scsr, dwarfsck and dwarfsextract. No compiler is required. Listing is a quick inspection. Checking and extracting scan integrity first. Extract to a new directory. A failed restore can leave partial files. For direct read-only access on a FUSE host, use the upstream dwarfs command with the image and an empty mountpoint.

**Scope.** Use trusted images and private working directories only. Block checks detect damage but do not authenticate the author. The 64 MiB cache setting and two reader workers are tuning parameters. There is no sandbox or hard resource budget. Ownership, modes, extended attributes and hard-link identity are outside the comparison. Keep original backups. This version has no encryption, adaptive placement, writable overlay or optical recording.

## Reproduce the experiment

Run `cargo test --locked --offline` with DwarFS on PATH. The integration test exercises Unicode names, empty entries, multi-buffer comparisons, damaged data, recursive output, existing destinations and links. After the release build, run `python3 benchmarks/run.py` with about 400 MiB free.

| Synthetic input | Logical bytes | Image bytes | Ratio |
| --- | ---: | ---: | ---: |
| Snapshots and CSV | 68,801,269 | 5,054,031 | 13.61× |
| Same plus eight compressed files | 102,365,989 | 38,623,492 | 2.65× |
| Compressed files alone | 33,564,720 | 33,566,137 | 1.00× |

One Linux x86-64 run with DwarFS 0.15.10. All restored file hashes matched SHA-256 manifests. Seed 20261224 generates sixteen 4 MiB snapshots with four 4 KiB edits per revision, 120,000 CSV rows and eight individually zlib-compressed random inputs. This reconstructs the earlier workload from its description. Metadata, tool versions and paths can change exact sizes. These measurements cover virtual images only. The packed case grew by 1,417 bytes.

## Principles
- Compile globally. Reconstruct locally. Update incrementally.
- Learn continuously. Rewrite sparingly. Preserve faithfully.
- Separate a lightweight reader from the optimizing compiler.
- Use deterministic, bounded reconstruction; optional ML may advise optimization but never determine correctness.

## Roadmap
- v0.1: Rust CLI orchestration of DwarFS, independent read-only access, round-trip verification and reproducible benchmarks.
- v0.2: Persistent staging, transactional commits and recovery.
- v0.3: Statistical access tracking and adaptive optimization.
- v0.4: Optical-aware placement and DVD-RW integration.
- Later: bounded reconstruction bytecode, optional authenticated encryption and compatibility targets.

## Research targets
5:1 and 7:1 effective compression are experimental targets for suitable data, not universal capacity guarantees. Measure physical image size, metadata overhead, read latency, memory, write amplification and exact reconstruction. Compare against DwarFS and conventional compressors. External dictionaries must be accounted for separately.

## Security goals and licensing

Future readers should bound reconstruction resources and support authenticated encryption. Never execute arbitrary reconstruction code. Project license selection remains pending. Upstream tools are installed separately and retain their own licenses.
