#!/usr/bin/env python3
"""Measure Scriptosyne engine & GUI binary sizes, startup latency, peak RSS, and dependencies."""
import os
import pathlib
import resource
import subprocess
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
REL = ROOT / "target" / "release"

def file_size(p: pathlib.Path) -> str:
    if not p.is_file():
        return "not built on this host"
    sz = p.stat().st_size
    return f"{sz:,} B ({sz / 1024:.1f} KiB)"

print("=== Scriptosyne Resource & Footprint Measurements ===")
print(f"Host: {os.uname().sysname} {os.uname().machine}")
print()
print("1. Executable sizes (release, stripped, LTO, zero Cargo deps):")
for name in ["scsc", "scsr", "scs", "scs-mount-fuse"]:
    print(f"  {name:20s}: {file_size(REL / name)}")
for label, path in [
    ("macOS SwiftUI GUI", ROOT / "dist/Scriptosyne.app/Contents/MacOS/Scriptosyne"),
    ("Linux FLTK GUI", ROOT / "dist/linux/bin/scriptosyne-gui"),
    ("Windows Win32 GUI", ROOT / "dist/windows/Scriptosyne.exe"),
]:
    print(f"  {label:20s}: {file_size(path)}")

scs = REL / "scs"
if scs.is_file():
    print()
    print("2. Engine startup + hello/shutdown RPC round-trip latency (10 runs):")
    with tempfile.TemporaryDirectory() as tmp:
        payload = b'{"id":1,"protocol":"1.0","cmd":"hello"}\n{"id":2,"protocol":"1.0","cmd":"shutdown"}\n'
        times_ms = []
        for _ in range(10):
            t0 = time.perf_counter()
            p = subprocess.run(
                [str(scs), "--workspace", tmp, "gui-engine"],
                input=payload,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                check=True,
            )
            t1 = time.perf_counter()
            times_ms.append((t1 - t0) * 1000.0)
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        avg_ms = sum(times_ms) / len(times_ms)
        min_ms = min(times_ms)
        print(f"  Min startup+RPC latency: {min_ms:.2f} ms")
        print(f"  Avg startup+RPC latency: {avg_ms:.2f} ms")
        print(f"  Peak child RSS:          {usage.ru_maxrss:,} KiB ({usage.ru_maxrss / 1024:.2f} MiB)")

    print()
    print("3. Shared library dependency footprint (`ldd target/release/scs`):")
    ldd = subprocess.run(["ldd", str(scs)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if ldd.returncode == 0:
        for line in ldd.stdout.strip().splitlines():
            print(f"  {line.strip()}")
