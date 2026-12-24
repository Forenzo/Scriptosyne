# Scriptosyne

![Scriptosyne official symbol](assets/logo.svg)

**Adaptive Computational Storage Engine**

*Store intelligently. Reconstruct faithfully.*

Scriptosyne is an experimental offline storage architecture targeting lossless capacity amplification, access acceleration and media longevity. Its initial research platform is 8 cm DVD-RW; the engine is intended to be medium-independent.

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

## Security
Read-only by default; validate untrusted images, enforce resource limits, verify integrity, and never execute arbitrary reconstruction code. Optional authenticated encryption is planned. Format obscurity is not security.

## Status
Project charter only; implementation and license selection pending. Review upstream DwarFS licensing before distribution.
