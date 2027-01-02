#!/usr/bin/env python3
"""Render every Vyro icon from assets/icons/vyro-tray-white.svg.

No dependencies: the mark is two filled paths (M, L and C only), so this reads
them, scan-converts with antialiasing and writes PNG and ICO files.

    python3 scripts/generate-icons.py
"""

import re
import struct
import zlib
from pathlib import Path

ICONS = Path(__file__).resolve().parent.parent / "assets" / "icons"
SOURCE = ICONS / "vyro-tray-white.svg"
ROWS = 16  # vertical samples per pixel; horizontal coverage is exact


def outlines():
    """The paths as polygons in the SVG's 64-unit view box."""
    svg = SOURCE.read_text(encoding="utf-8")
    tx, ty, scale = map(float, re.search(r"translate\((\S+) (\S+)\) scale\((\S+)\)", svg).groups())
    polygons = []
    for data in re.findall(r'<path d="([^"]+)"', svg):
        tokens = re.findall(r"[MLC]|-?\d+(?:\.\d+)?", data)
        points, command, i = [], "", 0

        def point():
            nonlocal i
            x, y = float(tokens[i]), float(tokens[i + 1])
            i += 2
            return (x * scale + tx, y * scale + ty)

        while i < len(tokens):
            if tokens[i] in "MLC":
                command = tokens[i]
                i += 1
            if command == "C":
                a, b, c, d = points[-1], point(), point(), point()
                for step in range(1, 25):
                    t = step / 24
                    u = 1 - t
                    points.append(
                        tuple(
                            u**3 * a[k] + 3 * u * u * t * b[k] + 3 * u * t * t * c[k] + t**3 * d[k]
                            for k in (0, 1)
                        )
                    )
            else:
                points.append(point())
        polygons.append(points)
    return polygons


GAP = 4.01  # the SVG's clearance between the V and the triangle, in view-box units
AWAY = (-0.47, -0.88)  # from the V to the triangle, across that clearance


def fitted(size):
    """The paths in pixels, filling the width: for icons drawn among other icons.

    The mark keeps its shape and is centred, with no margin up to 24 px, one
    pixel up to 48 px and 1/32 above. Up to 20 px the triangle is moved off the V
    so that the gap stays clear, and the top of the mark sits on a pixel row.
    """
    v, triangle = outlines()
    margin = 0 if size <= 24 else 1 if size <= 48 else size / 32
    extra = 0.0
    if size <= 20:
        scale = (size - 2 * margin) / width_of([*v, *triangle])
        extra = max(0.0, 1.6 / scale - GAP)
    triangle = [(x + AWAY[0] * extra, y + AWAY[1] * extra) for x, y in triangle]
    xs, ys = zip(*v, *triangle)
    scale = (size - 2 * margin) / (max(xs) - min(xs))
    left = margin - min(xs) * scale
    top = round((size - (max(ys) - min(ys)) * scale) / 2) - min(ys) * scale
    return [[(x * scale + left, y * scale + top) for x, y in path] for path in (v, triangle)]


def width_of(points):
    xs = [x for x, _ in points]
    return max(xs) - min(xs)


def coverage(size, fit=False):
    """Alpha (0-255) of each pixel of a `size` square, even-odd fill per path.

    `fit` fills the canvas; otherwise the SVG's own margin is kept.
    """
    total = [0.0] * (size * size)
    paths = fitted(size) if fit else [[(x * size / 64, y * size / 64) for x, y in p] for p in outlines()]
    for points in paths:
        edges = [(a, b) for a, b in zip(points, points[1:] + points[:1]) if a[1] != b[1]]
        for row in range(size * ROWS):
            y = (row + 0.5) / ROWS
            crossings = sorted(
                ax + (y - ay) * (bx - ax) / (by - ay)
                for (ax, ay), (bx, by) in edges
                if min(ay, by) <= y < max(ay, by)
            )
            base = (row // ROWS) * size
            for left, right in zip(crossings[::2], crossings[1::2]):
                for column in range(max(int(left), 0), min(int(right) + 1, size)):
                    width = min(right, column + 1) - max(left, column)
                    if width > 0:
                        total[base + column] += width / ROWS
    return bytes(min(255, round(value * 255)) for value in total)


def png(size, alpha, grey):
    rows = b"".join(
        b"\0" + b"".join(bytes((grey, grey, grey, a)) for a in alpha[y * size : (y + 1) * size])
        for y in range(size)
    )

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows, 9))
        + chunk(b"IEND", b"")
    )


def dib(size, alpha, grey):
    """A 32-bit bitmap ICO entry: bottom-up BGRA followed by an empty AND mask."""
    header = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, size * size * 4, 0, 0, 0, 0)
    pixels = b"".join(
        bytes((grey, grey, grey, a))
        for y in reversed(range(size))
        for a in alpha[y * size : (y + 1) * size]
    )
    return header + pixels + bytes((size + 31) // 32 * 4 * size)


def ico(alphas, grey):
    sizes = sorted(alphas)
    images = [(png if size >= 256 else dib)(size, alphas[size], grey) for size in sizes]
    offset = 6 + 16 * len(sizes)
    directory = struct.pack("<HHH", 0, 1, len(sizes))
    for size, image in zip(sizes, images):
        side = size % 256
        directory += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(image), offset)
        offset += len(image)
    return directory + b"".join(images)


def main():
    margined = {size: coverage(size) for size in (256, 512)}
    full = {size: coverage(size, fit=True) for size in (16, 18, 20, 24, 28, 30, 32, 36, 40, 48, 64, 128)}
    icon = {size: full[size] for size in (16, 20, 24, 28, 30, 32, 40, 48, 64, 128)}
    icon[256] = margined[256]
    white, black = 255, 0
    files = {
        "vyro.ico": ico(icon, white),
        "tray.ico": ico(icon, white),
        "tray-light.ico": ico(icon, black),
        "vyro.png": png(512, margined[512], white),
        "vyro-window.png": png(256, coverage(256, fit=True), white),
        "vyro_white.png": png(64, full[64], white),
        "vyro_black.png": png(64, full[64], black),
        "trayTemplate.png": png(18, full[18], black),
        "trayTemplate@2x.png": png(36, full[36], black),
    }
    for name, data in files.items():
        (ICONS / name).write_bytes(data)
        print(f"{name}: {len(data)} bytes")


if __name__ == "__main__":
    main()
