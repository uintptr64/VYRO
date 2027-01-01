#!/usr/bin/env python3
"""Count the Windows parity statuses in docs/PARITY.md from the table itself."""
import argparse
import re
import sys
from collections import Counter
from pathlib import Path

STATUSES = {
    "done and tested",
    "complete but only provable on Windows",
    "partly written",
    "missing",
    "impossible",
    "removed",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", nargs="?", default="docs/PARITY.md")
    args = parser.parse_args()
    text = Path(args.path).read_text()
    rows = []
    bad = []
    for line in text.splitlines():
        if not re.match(r"^\| F\d{3} \|", line):
            continue
        parts = [p.strip() for p in line.strip().strip("|").split("|")]
        if len(parts) != 7:
            bad.append((line[:80], len(parts)))
            continue
        status = parts[3]
        if status not in STATUSES:
            bad.append((parts[0] + " unknown status: " + status, len(parts)))
            continue
        rows.append(parts)
    ids = [row[0] for row in rows]
    duplicates = sorted({i for i in ids if ids.count(i) > 1})
    present = {int(i[1:]) for i in ids}
    highest = max(present) if present else 0
    missing = sorted(set(range(1, highest + 1)) - present)
    counts = Counter(row[3] for row in rows)
    for status in [
        "done and tested",
        "complete but only provable on Windows",
        "partly written",
        "missing",
        "impossible",
        "removed",
    ]:
        print(f"{status}: {counts.get(status, 0)}")
    print(f"Total: {len(rows)}")
    if bad or duplicates or missing or len(rows) < 420 or len(rows) != highest:
        for item in bad:
            print(f"BAD ROW: {item}", file=sys.stderr)
        if duplicates:
            print(f"DUPLICATE IDS: {duplicates}", file=sys.stderr)
        if missing:
            print(f"MISSING IDS: {missing}", file=sys.stderr)
        if len(rows) < 420:
            print(f"Expected at least 420 valid rows, got {len(rows)}", file=sys.stderr)
        if len(rows) != highest:
            print(f"Expected contiguous F001..F{highest:03d}, got {len(rows)} rows", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
