#!/usr/bin/env python3
"""Make data/uxcast.ico, the icon of the Windows executable, from the SVG files.

Needs PyGObject and GdkPixbuf with support for SVG. Usage: scripts/make-ico.py
"""
import struct
from pathlib import Path

import gi

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf

DATA = Path(__file__).resolve().parent.parent / "data"
SIZES = {16: "uxcast-small", 20: "uxcast-small", 24: "uxcast-small"}
SIZES |= dict.fromkeys((32, 40, 48, 64, 256), "uxcast")


def picture(size, name):
    p = GdkPixbuf.Pixbuf.new_from_file_at_size(str(DATA / f"{name}.svg"), size, size)
    if size == 256:
        return p.save_to_bufferv("png", [], [])[1]
    rows, line = p.get_pixels(), p.get_rowstride()
    # Bitmap: from the bottom up, BGRA, then an unused mask
    header = struct.pack("<IiiHHIIiiII", 40, size, 2 * size, 1, 32, 0, 0, 0, 0, 0, 0)
    pixels = bytearray()
    for y in reversed(range(size)):
        for x in range(size):
            r, g, b, a = rows[y * line + x * 4 :][:4]
            pixels += bytes((b, g, r, a))
    return header + pixels + bytes((size + 31) // 32 * 4 * size)


pictures = {size: picture(size, name) for size, name in SIZES.items()}
at = 6 + 16 * len(pictures)
ico = struct.pack("<HHH", 0, 1, len(pictures))
for size, data in pictures.items():
    ico += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), at)
    at += len(data)
(DATA / "uxcast.ico").write_bytes(ico + b"".join(pictures.values()))
