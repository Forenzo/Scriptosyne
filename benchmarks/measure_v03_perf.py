#!/usr/bin/env python3
"""Measure v0.3.0-alpha.1 performance metrics: binary sizes, portable reader size,
engine startup, peak RAM, archive opening latency, time to first reconstructed file,
and sequential/random read latency."""
import os
import pathlib
import resource
import subprocess
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
REL = ROOT / "target" / "release"
SCS = REL / "scs"
SCSR = REL / "scsr"

def fmt_sz(p: pathlib.Path) -> str:
    if not p.exists():
        return "not built"
    sz = p.stat().st_size
    return f"{sz:,} B ({sz / 1024:.1f} KiB)"

print("=== Scriptosyne v0.3.0-alpha.1 Measured Performance Report ===")
print(f"Host: {os.uname().sysname} {os.uname().machine}")
print()
print("1. Executable & Reader Sizes (release, stripped, LTO):")
print(f"  scsc (compiler):        {fmt_sz(REL / 'scsc')}")
print(f"  scsr (portable reader): {fmt_sz(SCSR)}")
print(f"  scs  (full engine):     {fmt_sz(SCS)}")

with tempfile.TemporaryDirectory() as tmp:
    tmp_p = pathlib.Path(tmp)
    ws = tmp_p / "ws"
    sim = tmp_p / "sim.img"
    committed = tmp_p / "committed"
    src_dir = tmp_p / "src"
    src_dir.mkdir()
    (src_dir / "doc1.txt").write_bytes(b"Scriptosyne v0.3 benchmark text line.\n" * 4000)
    (src_dir / "doc2.bin").write_bytes(os.urandom(512 * 1024))

    # Build a v2 archive via scs
    subprocess.run([str(SCS), "--workspace", str(ws), "init", "--label", "Bench8cm"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([str(SCS), "--workspace", str(ws), "import", "--mode", "auto", str(src_dir)], check=True, stdout=subprocess.DEVNULL)
    subprocess.run([
        str(SCS), "--workspace", str(ws), "commit",
        "--backend", "sim", "--device", str(sim),
        "--archive-dir", str(committed), "--confirm-record"
    ], check=True, stdout=subprocess.DEVNULL)
    archive = next(committed.glob("*.scs"))

    # 2. Engine startup + hello/shutdown
    t0 = time.perf_counter()
    subprocess.run(
        [str(SCS), "--workspace", str(ws), "gui-engine"],
        input=b'{"id":1,"protocol":"1.1","cmd":"hello"}\n{"id":2,"protocol":"1.1","cmd":"shutdown"}\n',
        stdout=subprocess.DEVNULL, check=True,
    )
    startup_ms = (time.perf_counter() - t0) * 1000.0

    # 3. Archive open latency (read-only manifest inspection, zero full extraction)
    t0 = time.perf_counter()
    subprocess.run([str(SCS), "open", str(archive)], stdout=subprocess.DEVNULL, check=True)
    open_ms = (time.perf_counter() - t0) * 1000.0

    # 4. Time to first reconstructed file & cached seekable read via fuse-worker-ro
    reqs = (
        b'{"op":"read","path":"/Documents/doc1.txt","offset":0,"size":4096}\n'
        b'{"op":"read","path":"/Documents/doc1.txt","offset":65536,"size":4096}\n'
        b'{"op":"read","path":"/Documents/doc1.txt","offset":1024,"size":4096}\n'
    )
    t0 = time.perf_counter()
    subprocess.run([str(SCS), "fuse-worker-ro", str(archive), "--cache-mb", "32"], input=reqs, stdout=subprocess.DEVNULL, check=True)
    first_read_and_seeks_ms = (time.perf_counter() - t0) * 1000.0

    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    print()
    print("2. Measured Latencies & Active RAM:")
    print(f"  Engine startup + RPC hello:       {startup_ms:.2f} ms")
    print(f"  Archive open (manifest only):     {open_ms:.2f} ms")
    print(f"  First reconstruct + 2 seeks (RO): {first_read_and_seeks_ms:.2f} ms")
    print(f"  Peak child RSS (active):          {usage.ru_maxrss:,} KiB ({usage.ru_maxrss / 1024:.2f} MiB)")
