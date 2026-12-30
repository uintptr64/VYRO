#!/usr/bin/env python3
"""Fails if an outline stands out round a control in a screenshot.

Takes a screenshot path; for each element a line of pixels is read across its
left, top, right or bottom side. No pixel near the rim may be clearly lighter
than both the black outside and the fill inside.
"""

import struct
import sys
import zlib


def read_png(path):
    data = open(path, "rb").read()
    at, idat, width, height, channels = 8, b"", 0, 0, 0
    while at < len(data):
        size, kind = struct.unpack(">I4s", data[at : at + 8])
        body = data[at + 8 : at + 8 + size]
        if kind == b"IHDR":
            width, height, _, colour = struct.unpack(">IIBB", body[:10])
            channels = {2: 3, 6: 4}[colour]
        elif kind == b"IDAT":
            idat += body
        at += 12 + size
    raw = zlib.decompress(idat)
    stride = width * channels
    rows, previous, at = [], bytearray(stride), 0
    for _ in range(height):
        kind, row = raw[at], bytearray(raw[at + 1 : at + 1 + stride])
        at += 1 + stride
        for i in range(stride):
            a = row[i - channels] if i >= channels else 0
            b = previous[i]
            c = previous[i - channels] if i >= channels else 0
            if kind == 1:
                row[i] = (row[i] + a) & 255
            elif kind == 2:
                row[i] = (row[i] + b) & 255
            elif kind == 3:
                row[i] = (row[i] + (a + b) // 2) & 255
            elif kind == 4:
                p = a + b - c
                near = min((abs(p - a), 0, a), (abs(p - b), 1, b), (abs(p - c), 2, c))
                row[i] = (row[i] + near[2]) & 255
        rows.append(row)
        previous = row
    return channels, rows


# name, a point on the side (x, y), the step into the element (dx, dy).
# Sides are probed where no text or icon lies. Points at 1511x975, scale 1.
PROBES = [
    ("search field, top", (760, 47), (0, 1)),
    ("search field, bottom", (760, 81), (0, -1)),
    ("search field, left", (572, 70), (1, 0)),
    ("mood switch, top", (240, 141), (0, 1)),
    ("mood switch, right", (268, 156), (-1, 0)),
    ("filter field, top", (200, 185), (0, 1)),
    ("filter field, right", (268, 202), (-1, 0)),
    ("premium badge, top", (1279, 54), (0, 1)),
    ("premium badge, left", (1273, 60), (1, 0)),
]
# Divider lines, read across: (name, a point on the line, the step over it).
DIVIDERS = [
    ("title bar line", (400, 35), (0, 1)),
    ("sidebar line", (279, 500), (1, 0)),
    ("player bar line", (400, 887), (0, 1)),
]
# The brightest a divider may be on black, of 255.
DIVIDER_MAX = 20


def main():
    channels, rows = read_png(sys.argv[1])

    def light(x, y):
        r, g, b = rows[y][x * channels : x * channels + 3]
        return max(r, g, b)

    failed = 0
    for name, (x, y), (dx, dy) in PROBES:
        line = [light(x + dx * i, y + dy * i) for i in range(-5, 8)]
        outside, inside, rim = line[0], line[-1], max(line[1:-1])
        ok = rim <= max(outside, inside) + 6
        failed += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: {line}")
    for name, (x, y), (dx, dy) in DIVIDERS:
        peak = max(light(x + dx * i, y + dy * i) for i in range(-2, 3))
        ok = peak <= DIVIDER_MAX
        failed += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: {peak}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
