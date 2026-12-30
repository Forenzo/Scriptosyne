#!/usr/bin/env python3
"""Generate native macOS (.icns), Windows (.ico), and Linux (hicolor PNG) icon assets
from the untouched master Scriptosyne emblem (`assets/brand/scriptosyne-emblem-master.png`).

- Preserves transparency, aspect ratio, antique gold detailing, and 3D appearance.
- Trims unnecessary transparent margins using the alpha channel without clipping artwork.
- Uses Lanczos downsampling and lossless PNG compression (level 9, optimize=True).
- Zero runtime dependencies; requires only Pillow at build/asset-generation time.
"""
import io
import pathlib
import struct
from PIL import Image

ROOT = pathlib.Path(__file__).resolve().parent.parent
MASTER = ROOT / "assets" / "brand" / "scriptosyne-emblem-master.png"
ICONS_DIR = ROOT / "assets" / "icons"
LINUX_HICOLOR = ICONS_DIR / "linux" / "hicolor"


def trim_and_square(img: Image.Image, pad_ratio: float = 0.02) -> Image.Image:
    rgba = img.convert("RGBA")
    alpha = rgba.getchannel("A")
    # Find bounding box of pixels with alpha > 4 (ignores stray 1-2/255 invisible dust if any)
    mask = alpha.point(lambda a: 255 if a > 4 else 0)
    bbox = mask.getbbox()
    if bbox is None:
        bbox = rgba.getbbox() or (0, 0, rgba.width, rgba.height)
    cropped = rgba.crop(bbox)

    side = max(cropped.width, cropped.height)
    pad = int(round(side * pad_ratio))
    canvas_side = side + pad * 2
    canvas = Image.new("RGBA", (canvas_side, canvas_side), (0, 0, 0, 0))
    ox = (canvas_side - cropped.width) // 2
    oy = (canvas_side - cropped.height) // 2
    canvas.paste(cropped, (ox, oy), cropped)
    print(f"Master: {rgba.size}, alpha bbox: {bbox} -> trimmed {cropped.size} -> square {canvas.size}")
    return canvas


def encode_png(img: Image.Image, size: int) -> bytes:
    resized = img.resize((size, size), Image.Resampling.LANCZOS)
    buf = io.BytesIO()
    resized.save(buf, format="PNG", optimize=True, compress_level=9)
    return buf.getvalue()


def build_icns(square: Image.Image, out_path: pathlib.Path) -> None:
    """Write a native Apple ICNS container with standard + Retina PNG chunks up to 1024x1024."""
    chunk_specs = [
        (b"icp4", 16),    # 16x16
        (b"icp5", 32),    # 32x32
        (b"ic11", 32),    # 16x16@2x Retina
        (b"icp6", 64),    # 64x64
        (b"ic12", 64),    # 32x32@2x Retina
        (b"ic07", 128),   # 128x128
        (b"ic13", 256),   # 128x128@2x Retina
        (b"ic08", 256),   # 256x256
        (b"ic14", 512),   # 256x256@2x Retina
        (b"ic09", 512),   # 512x512
        (b"ic10", 1024),  # 512x512@2x Retina (1024x1024)
    ]
    png_cache = {}
    body = bytearray()
    for tag, px in chunk_specs:
        if px not in png_cache:
            png_cache[px] = encode_png(square, px)
        payload = png_cache[px]
        body.extend(tag)
        body.extend(struct.pack(">I", 8 + len(payload)))
        body.extend(payload)

    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as f:
        f.write(b"icns")
        f.write(struct.pack(">I", 8 + len(body)))
        f.write(body)
    print(f"Wrote macOS ICNS: {out_path} ({out_path.stat().st_size:,} bytes, {len(chunk_specs)} slots up to 1024x1024)")


def build_ico(square: Image.Image, out_path: pathlib.Path) -> None:
    """Write a multi-resolution Windows ICO containing PNG-compressed RGBA frames."""
    sizes = [16, 24, 32, 48, 64, 128, 256]
    frames = [(s, encode_png(square, s)) for s in sizes]
    out_path.parent.mkdir(parents=True, exist_ok=True)

    header = struct.pack("<HHH", 0, 1, len(frames))
    dir_entries = bytearray()
    image_data = bytearray()
    offset = 6 + 16 * len(frames)

    for s, payload in frames:
        w_byte = 0 if s >= 256 else s
        h_byte = 0 if s >= 256 else s
        dir_entries.extend(
            struct.pack("<BBBBHHII", w_byte, h_byte, 0, 0, 1, 32, len(payload), offset)
        )
        image_data.extend(payload)
        offset += len(payload)

    out_path.write_bytes(header + dir_entries + image_data)
    print(f"Wrote Windows ICO: {out_path} ({out_path.stat().st_size:,} bytes, sizes={sizes})")


def build_linux_pngs(square: Image.Image) -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256, 512]
    total = 0
    for s in sizes:
        dest = LINUX_HICOLOR / f"{s}x{s}" / "apps" / "scriptosyne.png"
        dest.parent.mkdir(parents=True, exist_ok=True)
        data = encode_png(square, s)
        dest.write_bytes(data)
        total += len(data)
    print(f"Wrote Linux hicolor PNGs ({sizes}): {total:,} bytes total")


def build_ui_display_pngs(square: Image.Image) -> None:
    for s in [256, 512]:
        dest = ROOT / "assets" / "brand" / f"scriptosyne-emblem-{s}.png"
        data = encode_png(square, s)
        dest.write_bytes(data)
        print(f"Wrote UI display PNG: {dest} ({len(data):,} bytes)")


def main() -> None:
    if not MASTER.is_file():
        raise SystemExit(f"Master emblem not found at {MASTER}")
    img = Image.open(MASTER)
    square = trim_and_square(img)
    build_icns(square, ICONS_DIR / "Scriptosyne.icns")
    build_ico(square, ICONS_DIR / "Scriptosyne.ico")
    build_linux_pngs(square)
    build_ui_display_pngs(square)


if __name__ == "__main__":
    main()
