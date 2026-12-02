#!/usr/bin/env python3
"""Generate assets/vane.ico: Vane's multi-resolution application icon.

Original artwork: an obsidian rounded tile carrying a warm-amber chevron inside a compass ring
with cardinal tick marks.
Released under the repository license (MIT OR Apache-2.0). Standard library only, deterministic output. Re-run after changing the artwork:

    python3 assets/gen_vane_ico.py

Sizes 16/24/32/48/256 are stored as PNG-compressed ICO images (Windows Vista and newer).
"""

import math
import struct
import zlib
from pathlib import Path

SIZES = (16, 24, 32, 48, 256)

# Obsidian tile, warm amber emblem (sRGB, 0..255).
OBSIDIAN_TOP = (38, 42, 50)
OBSIDIAN_BOTTOM = (14, 16, 20)
AMBER_TOP = (255, 210, 122)
AMBER_BOTTOM = (240, 150, 46)
RIM = (255, 255, 255)


def lerp(a, b, t):
    return tuple(a[i] + (b[i] - a[i]) * t for i in range(3))


def round_rect_distance(x, y, half, radius):
    """Signed distance to a centered rounded square (negative inside)."""
    qx = abs(x - 0.5) - (half - radius)
    qy = abs(y - 0.5) - (half - radius)
    outside = math.hypot(max(qx, 0.0), max(qy, 0.0))
    inside = min(max(qx, qy), 0.0)
    return outside + inside - radius


def segment_distance(px, py, ax, ay, bx, by):
    dx, dy = bx - ax, by - ay
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)))
    return math.hypot(px - (ax + t * dx), py - (ay + t * dy))


def shade(size, x, y):
    """Return premultiplied (r, g, b, a) for one sample at normalized coordinates."""
    ring = size >= 24
    stroke = 0.105 if ring else 0.15
    points = (
        ((0.405, 0.335), (0.615, 0.5), (0.405, 0.665))
        if ring
        else ((0.36, 0.26), (0.66, 0.5), (0.36, 0.74))
    )

    tile = round_rect_distance(x, y, 0.48, 0.225)
    if tile > 0.0:
        return (0.0, 0.0, 0.0, 0.0)

    color = lerp(OBSIDIAN_TOP, OBSIDIAN_BOTTOM, y)
    if tile > -0.012:
        color = lerp(color, RIM, 0.14)

    amber = lerp(AMBER_TOP, AMBER_BOTTOM, y)
    if ring and abs(math.hypot(x - 0.5, y - 0.5) - 0.335) <= 0.026:
        color = lerp(color, amber, 0.85)

    if size >= 32:
        for angle in (0.0, 90.0, 180.0, 270.0):
            ux, uy = math.cos(math.radians(angle)), math.sin(math.radians(angle))
            inner, outer = 0.335 - 0.07, 0.335 - 0.026
            tick = segment_distance(
                x, y, 0.5 + ux * inner, 0.5 + uy * inner, 0.5 + ux * outer, 0.5 + uy * outer
            )
            if tick <= 0.016:
                color = lerp(color, amber, 0.85)

    reach = min(
        segment_distance(x, y, *points[0], *points[1]),
        segment_distance(x, y, *points[1], *points[2]),
    )
    if reach <= stroke / 2.0:
        color = amber
    return (color[0], color[1], color[2], 1.0)


def render(size):
    samples = 4 if size >= 128 else 8
    step = 1.0 / samples
    pixels = bytearray()
    for row in range(size):
        pixels.append(0)  # PNG filter type: none
        for col in range(size):
            acc = [0.0, 0.0, 0.0, 0.0]
            for sy in range(samples):
                for sx in range(samples):
                    x = (col + (sx + 0.5) * step) / size
                    y = (row + (sy + 0.5) * step) / size
                    r, g, b, a = shade(size, x, y)
                    acc[0] += r * a
                    acc[1] += g * a
                    acc[2] += b * a
                    acc[3] += a
            alpha = acc[3] / (samples * samples)
            if acc[3] == 0.0:
                pixels.extend((0, 0, 0, 0))
            else:
                pixels.extend(
                    (
                        round(acc[0] / acc[3]),
                        round(acc[1] / acc[3]),
                        round(acc[2] / acc[3]),
                        round(alpha * 255),
                    )
                )
    return bytes(pixels)


def chunk(tag, data):
    body = tag + data
    return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)


def png(size, raw):
    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(raw, 9))
        + chunk(b"IEND", b"")
    )


def build_ico():
    images = [(size, png(size, render(size))) for size in SIZES]
    directory = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = b""
    payload = b""
    for size, data in images:
        dim = 0 if size >= 256 else size
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        payload += data
        offset += len(data)
    return directory + entries + payload


def main():
    target = Path(__file__).resolve().parent / "vane.ico"
    target.write_bytes(build_ico())
    print(f"wrote {target} ({target.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
