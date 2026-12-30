#!/usr/bin/env python3
"""Regenerate resources/icon.png and resources/AppIcon.icns from the logo art.

The source art (not committed) is a 1600x1600 image: a dark rounded square
on a black border. Measured on that art, the rounded square spans
x/y 113..1486 with a 250px corner radius, so the crop below is the square
itself and the mask re-applies its corners as alpha instead of keeping the
black border.

The master is 1024x1024 with the square at 824x824 centred — a 100px
transparent margin on each side, Apple's macOS icon grid — so the Dock and
Finder do not render Vitals a size larger than its neighbours. The .icns is
written directly (PNG payloads under the usual type codes) because the
machine that produced it had no iconutil; iconutil would emit the same ten
entries from the same sizes.

Usage: scripts/make-icon.py <source-image>   (needs Pillow)
"""

import io
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw

CROP = (113, 113, 1487, 1487)  # the rounded square, border excluded
RADIUS = 250  # its corner radius in source pixels
MASTER = 1024
BODY = 824  # 100px margin each side: the macOS icon grid

# (icns type code, pixel size): the ten entries iconutil writes for a full
# iconset — 16/32/64/128/256/512/1024, @2x variants sharing sizes.
ENTRIES = [
    (b"icp4", 16),
    (b"icp5", 32),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic13", 256),
    (b"ic09", 512),
    (b"ic14", 512),
    (b"ic10", 1024),
]


def master(source: Path) -> Image.Image:
    art = Image.open(source).convert("RGB").crop(CROP)
    # Rounded-corner alpha, drawn at 4x and downscaled for antialiasing.
    scale = 4
    mask = Image.new("L", (art.width * scale, art.height * scale), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, mask.width - 1, mask.height - 1),
        radius=RADIUS * scale,
        fill=255,
    )
    body = art.convert("RGBA")
    body.putalpha(mask.resize(art.size, Image.LANCZOS))
    body = body.resize((BODY, BODY), Image.LANCZOS)
    canvas = Image.new("RGBA", (MASTER, MASTER), (0, 0, 0, 0))
    margin = (MASTER - BODY) // 2
    canvas.paste(body, (margin, margin), body)
    return canvas


def icns(image: Image.Image) -> bytes:
    entries = b""
    for code, size in ENTRIES:
        buf = io.BytesIO()
        image.resize((size, size), Image.LANCZOS).save(buf, "PNG")
        payload = buf.getvalue()
        entries += code + struct.pack(">I", len(payload) + 8) + payload
    return b"icns" + struct.pack(">I", len(entries) + 8) + entries


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    root = Path(__file__).resolve().parent.parent
    image = master(Path(sys.argv[1]))
    image.save(root / "resources" / "icon.png")
    (root / "resources" / "AppIcon.icns").write_bytes(icns(image))
    print("wrote resources/icon.png and resources/AppIcon.icns")


if __name__ == "__main__":
    main()
