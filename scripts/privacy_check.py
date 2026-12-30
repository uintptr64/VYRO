#!/usr/bin/env python3
"""Precise build-machine privacy check for packaged files and executables.

Fails on the build machine's private identifiers (home path, username, hostname,
git email) without printing the matched private value. Known third-party addresses
in upstream licence texts and TLS root metadata are not private identifiers.
"""
import argparse
import getpass
import re
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

EMAIL_RE = re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}")


def _git_email(source_dir):
    try:
        value = subprocess.check_output(
            ["git", "config", "--get", "user.email"], cwd=source_dir, text=True, stderr=subprocess.DEVNULL
        ).strip()
        return value
    except Exception:
        return ""


def machine_identifiers(source_dir):
    home = str(Path.home())
    username = getpass.getuser()
    hostname = socket.gethostname()
    values = [
        ("home-path", home),
        ("home-path", home.replace("/", "\\")),
        ("username", username),
        ("hostname", hostname),
    ]
    short = hostname.split(".")[0]
    if short and short != hostname:
        values.append(("hostname", short))
    email = _git_email(source_dir)
    if email:
        values.append(("git-email", email))
    return [(cat, val.encode("utf-8", "ignore")) for cat, val in values if val and len(val) >= 3]


def _safe_boundary(data, start, end):
    # Skip matches embedded in binary font/glyph tables (control-byte delimited).
    for idx in (start - 1, end):
        if 0 <= idx < len(data):
            byte = data[idx]
            if 1 <= byte < 32 and byte not in (9, 10, 13):
                return False
    return True


def _find_identifier(data, category, value):
    if category in ("home-path", "hostname", "git-email"):
        needle = value.lower() if category == "git-email" else value
        hay = data.lower() if category == "git-email" else data
        start = 0
        while True:
            idx = hay.find(needle, start)
            if idx < 0:
                return None
            return idx
    # username: ignore isolated font language tags delimited by control bytes
    start = 0
    while True:
        idx = data.find(value, start)
        if idx < 0:
            return None
        if _safe_boundary(data, idx, idx + len(value)):
            return idx
        start = idx + 1


def scan_file(path, identifiers):
    data = Path(path).read_bytes()
    failures = []
    for category, value in identifiers:
        idx = _find_identifier(data, category, value)
        if idx is not None:
            failures.append(f"privacy: {category} identifier found in {Path(path).name} at offset 0x{idx:x}")
    return failures


def scan_paths(paths, identifiers):
    failures = []
    for raw in paths:
        path = Path(raw)
        if not path.exists():
            continue
        files = [path] if path.is_file() else [p for p in path.rglob("*") if p.is_file()]
        for file in files:
            failures.extend(scan_file(file, identifiers))
    return failures


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        fake_ids = [
            ("home-path", b"/home/private-user"),
            ("username", b"private-user"),
            ("hostname", b"private-host-42"),
            ("git-email", b"private@example.test"),
        ]
        clean = root / "clean.txt"
        clean.write_text("public package text and appro@openssl.org\n")
        if scan_file(clean, fake_ids):
            raise SystemExit("privacy self-test: clean file flagged")
        bad = root / "bad.txt"
        bad.write_text("prefix /home/private-user suffix private@example.test\n")
        failures = scan_file(bad, fake_ids)
        if len(failures) < 2:
            raise SystemExit("privacy self-test: private identifiers not detected")
        joined = "\n".join(failures)
        for _cat, value in fake_ids:
            if value.decode() in joined:
                raise SystemExit("privacy self-test: failure message leaked a private value")
        # Font language tag with control-byte boundaries must not flag the username.
        font = root / "font.bin"
        font.write_bytes(b"\x00\x06private-user\x07uniF0FF\x00")
        if scan_file(font, fake_ids):
            raise SystemExit("privacy self-test: font language tag flagged")
    print("privacy_check self-test: OK")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-dir", default=str(Path(__file__).resolve().parent.parent))
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("paths", nargs="*")
    args = parser.parse_args(argv)
    if args.self_test:
        return self_test()
    ids = machine_identifiers(Path(args.source_dir).resolve())
    failures = scan_paths(args.paths, ids)
    for failure in failures:
        print(failure, file=sys.stderr)
    if failures:
        return 1
    print("privacy_check: OK")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
