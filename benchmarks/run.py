"""Reconstructed workload with a fixed seed. Run from the repository root."""
import hashlib
import pathlib
import random
import subprocess
import tempfile
import time
import zlib

BIN = pathlib.Path("target/release").resolve()
MIB = 1024**2


def manifest(root):
    return {f.relative_to(root): hashlib.sha256(f.read_bytes()).digest()
            for f in root.rglob("*") if f.is_file()}


def measure(root, src, name):
    image = root / (name + ".scs")
    out = root / (name + "-out")
    start = time.monotonic()
    subprocess.run([BIN / "scsc", src, image], check=True)
    mid = time.monotonic()
    subprocess.run([BIN / "scsr", "extract", image, out], check=True)
    end = time.monotonic()
    if manifest(src) != manifest(out):
        raise RuntimeError("Round trip failed")
    print(f"{name}: SHA-256 OK, build+verify {mid-start:.3f}s, check+restore {end-mid:.3f}s", flush=True)


with tempfile.TemporaryDirectory() as tmp:
    root = pathlib.Path(tmp)
    src = root / "input"
    src.mkdir()
    rng = random.Random(20261224)
    data = bytearray(rng.randbytes(4*MIB))
    for i in range(16):
        if i:
            for index in rng.sample(range(1024), 4):
                data[index*4096:(index+1)*4096] = rng.randbytes(4096)
        (src / f"snapshot-{i:02}.bin").write_bytes(data)
    with (src / "rows.csv").open("w", encoding="ascii") as f:
        for i in range(120000):
            f.write(f"{i},{i%128},{rng.randrange(10000)}\n")
    measure(root, src, "versions")
    packed = src / "packed"
    packed.mkdir()
    for i in range(8):
        (packed / f"{i}.z").write_bytes(zlib.compress(rng.randbytes(4*MIB)))
    measure(root, src, "mixed")
    measure(root, packed, "packed")
