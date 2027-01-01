#!/usr/bin/env python3
"""Screenshot metrics used by the E2E checks (needs ffmpeg)."""
import subprocess
import sys


def ink(path: str) -> float:
    """Percentage of pixels that are not black."""
    pixels = subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-i", path, "-f", "rawvideo", "-pix_fmt", "gray", "-"],
        capture_output=True, check=True, timeout=10).stdout
    return round(100.0 * sum(1 for p in pixels if p > 8) / max(len(pixels), 1), 2)


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("ink",):
        print("usage: image_metrics.py ink <png>", file=sys.stderr)
        sys.exit(2)
    print(ink(sys.argv[2]))
