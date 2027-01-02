#!/usr/bin/env python3
"""Build a small, deterministic RPM package without root or rpmbuild.

The rewrite only has rootless build tools on the build box (no rpmbuild/rpm), so this
script writes the RPM v3 lead, signature header, header and gzip-compressed cpio payload
directly. It is intentionally narrow: regular files and directories only, no scripts,
symlinks or subpackages.

Usage:
  scripts/build-rpm.py --root DIR --out FILE --version VER --arch x86_64|aarch64
                       [--name vyro] [--release 1] [--epoch SECONDS]
                       [--summary TEXT] [--description TEXT] [--license TEXT] [--url URL]
"""
import argparse
import gzip
import hashlib
import os
import stat
import struct
import sys
from pathlib import Path

TAG_NAME = 1000
TAG_VERSION = 1001
TAG_RELEASE = 1002
TAG_SUMMARY = 1004
TAG_DESCRIPTION = 1005
TAG_BUILDTIME = 1006
TAG_BUILDHOST = 1007
TAG_SIZE = 1009
TAG_LICENSE = 1014
TAG_GROUP = 1016
TAG_URL = 1020
TAG_OS = 1021
TAG_ARCH = 1022
TAG_FILESIZES = 1028
TAG_FILEMODES = 1030
TAG_FILERDEVS = 1033
TAG_FILEMTIMES = 1034
TAG_FILEDIGESTS = 1035
TAG_FILELINKTOS = 1036
TAG_FILEFLAGS = 1037
TAG_FILEUSERNAME = 1039
TAG_FILEGROUPNAME = 1040
TAG_SOURCERPM = 1044
TAG_FILEVERIFYFLAGS = 1045
TAG_PROVIDENAME = 1047
TAG_DIRINDEXES = 1116
TAG_BASENAMES = 1117
TAG_DIRNAMES = 1118
TAG_PAYLOADFORMAT = 1124
TAG_PAYLOADCOMPRESSOR = 1125
TAG_PAYLOADFLAGS = 1126
TAG_PAYLOADDIGEST = 5011
TAG_PAYLOADDIGESTALGO = 5012

SIG_SIZE = 1000
SIG_MD5 = 1004
SIG_PAYLOADSIZE = 1007
SIG_SHA1 = 269
SIG_SHA256 = 273

TYPE_INT16 = 3
TYPE_INT32 = 4
TYPE_STRING = 6
TYPE_BIN = 7
TYPE_STRING_ARRAY = 8
TYPE_I18NSTRING = 9


def cstr(text: str) -> bytes:
    return text.encode("utf-8") + b"\0"


def add_string(tag, text):
    return (tag, TYPE_STRING, 1, cstr(text))


def add_i18n(tag, text):
    return (tag, TYPE_I18NSTRING, 1, cstr(text))


def add_i32(tag, values):
    return (tag, TYPE_INT32, len(values), struct.pack(f">{len(values)}I", *values))


def add_i16(tag, values):
    return (tag, TYPE_INT16, len(values), struct.pack(f">{len(values)}H", *values))


def add_string_array(tag, values):
    return (tag, TYPE_STRING_ARRAY, len(values), b"".join(cstr(value) for value in values))


def header_bytes(entries):
    """Serialize an RPM header structure (magic, index table, data store)."""
    store = bytearray()
    index = bytearray()
    for tag, typ, count, data in sorted(entries, key=lambda entry: entry[0]):
        align = 2 if typ == TYPE_INT16 else 4 if typ == TYPE_INT32 else 1
        padding = (-len(store)) % align
        if padding:
            store.extend(b"\0" * padding)
        offset = len(store)
        store.extend(data)
        index.extend(struct.pack(">IIII", tag, typ, offset, count))
    return (
        b"\x8e\xad\xe8\x01"
        + b"\0\0\0\0"
        + struct.pack(">II", len(entries), len(store))
        + index
        + store
    )


def collect_tree(root: Path):
    """Returns sorted (rpm_path, kind, mode, data, mtime) entries including parent dirs."""
    entries = {}
    root = root.resolve()
    for current, dirs, files in os.walk(root):
        dirs.sort()
        files.sort()
        current_path = Path(current)
        for name in dirs:
            path = current_path / name
            rel = path.relative_to(root).as_posix()
            rpm_path = "/" + rel
            entries[rpm_path] = ("dir", 0o40755, b"", path)
        for name in files:
            path = current_path / name
            if path.is_symlink():
                raise SystemExit(f"build-rpm: refusing symlink in package root: {path}")
            rel = path.relative_to(root).as_posix()
            rpm_path = "/" + rel
            mode = 0o100000 | stat.S_IMODE(path.stat().st_mode)
            entries[rpm_path] = ("file", mode, path.read_bytes(), path)
    # Add missing parent directories (e.g. /usr, /usr/bin) so the payload installs cleanly.
    for rpm_path in list(entries):
        parent = Path(rpm_path).parent
        while str(parent) not in ("/", "."):
            key = parent.as_posix()
            if key not in entries:
                entries[key] = ("dir", 0o40755, b"", None)
            parent = parent.parent
    ordered = []
    for rpm_path in sorted(entries):
        kind, mode, data, source = entries[rpm_path]
        ordered.append((rpm_path, kind, mode, data, source))
    return ordered


def cpio_newc(entries, epoch):
    out = bytearray()
    ino = 1
    for rpm_path, kind, mode, data, _source in entries:
        name = ("./" + rpm_path.lstrip("/")).encode("utf-8") + b"\0"
        fields = [
            ino,
            mode,
            0,
            0,
            2 if kind == "dir" else 1,
            epoch,
            len(data),
            0,
            0,
            0,
            0,
            len(name),
            0,
        ]
        out.extend(b"070701" + b"".join(f"{value:08x}".encode() for value in fields))
        out.extend(name)
        out.extend(b"\0" * ((-len(out)) % 4))
        out.extend(data)
        out.extend(b"\0" * ((-len(out)) % 4))
        ino += 1
    name = b"TRAILER!!!\0"
    fields = [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, len(name), 0]
    out.extend(b"070701" + b"".join(f"{value:08x}".encode() for value in fields))
    out.extend(name)
    out.extend(b"\0" * ((-len(out)) % 4))
    return bytes(out)


def build_rpm(args):
    root = Path(args.root)
    if not root.is_dir():
        raise SystemExit(f"build-rpm: package root not found: {root}")
    arch = args.arch
    epoch = int(args.epoch)
    entries = collect_tree(root)

    file_sizes = []
    file_modes = []
    file_mtimes = []
    file_digests = []
    file_users = []
    file_groups = []
    dir_names = []
    dir_indexes = []
    base_names = []
    for rpm_path, kind, mode, data, source in entries:
        path_obj = Path(rpm_path)
        dirname = path_obj.parent.as_posix().rstrip("/") + "/"
        basename = path_obj.name
        if dirname not in dir_names:
            dir_names.append(dirname)
        dir_indexes.append(dir_names.index(dirname))
        base_names.append(basename)
        file_sizes.append(len(data) if kind == "file" else 0)
        file_modes.append(mode)
        file_mtimes.append(epoch)
        file_digests.append(hashlib.sha256(data).hexdigest() if kind == "file" else "")
        file_users.append("root")
        file_groups.append("root")

    payload = cpio_newc(entries, epoch)
    compressed = gzip.compress(payload, compresslevel=9, mtime=0)
    installed_size = sum(file_sizes)
    release = args.release
    sourcerpm = f"{args.name}-{args.version}-{release}.src.rpm"

    header_entries = [
        add_string(TAG_NAME, args.name),
        add_string(TAG_VERSION, args.version),
        add_string(TAG_RELEASE, release),
        add_i18n(TAG_SUMMARY, args.summary),
        add_i18n(TAG_DESCRIPTION, args.description),
        add_i32(TAG_BUILDTIME, [epoch]),
        add_string(TAG_BUILDHOST, "localhost"),
        add_i32(TAG_SIZE, [installed_size]),
        add_string(TAG_LICENSE, args.license),
        add_i18n(TAG_GROUP, "Applications/Multimedia"),
        add_string(TAG_URL, args.url),
        add_string(TAG_OS, "linux"),
        add_string(TAG_ARCH, arch),
        add_i32(TAG_FILESIZES, file_sizes),
        add_i16(TAG_FILEMODES, file_modes),
        add_i16(TAG_FILERDEVS, [0] * len(entries)),
        add_i32(TAG_FILEMTIMES, file_mtimes),
        add_string_array(TAG_FILEDIGESTS, file_digests),
        add_string_array(TAG_FILELINKTOS, [""] * len(entries)),
        add_i32(TAG_FILEFLAGS, [0] * len(entries)),
        add_string_array(TAG_FILEUSERNAME, file_users),
        add_string_array(TAG_FILEGROUPNAME, file_groups),
        add_string(TAG_SOURCERPM, sourcerpm),
        add_i32(TAG_FILEVERIFYFLAGS, [0xFFFFFFFF] * len(entries)),
        add_string_array(TAG_PROVIDENAME, [args.name]),
        add_i32(TAG_DIRINDEXES, dir_indexes),
        add_string_array(TAG_BASENAMES, base_names),
        add_string_array(TAG_DIRNAMES, dir_names),
        add_string(TAG_PAYLOADFORMAT, "cpio"),
        add_string(TAG_PAYLOADCOMPRESSOR, "gzip"),
        add_string(TAG_PAYLOADFLAGS, "9"),
        add_string(TAG_PAYLOADDIGEST, hashlib.sha256(compressed).hexdigest()),
        add_i32(TAG_PAYLOADDIGESTALGO, [8]),  # SHA-256
    ]
    main_header = header_bytes(header_entries)
    signed_data = main_header + compressed

    sig_entries = [
        (SIG_SIZE, TYPE_INT32, 1, struct.pack(">I", len(signed_data))),
        (SIG_MD5, TYPE_BIN, 16, hashlib.md5(signed_data).digest()),
        (SIG_PAYLOADSIZE, TYPE_INT32, 1, struct.pack(">I", len(payload))),
        (SIG_SHA1, TYPE_STRING, 1, cstr(hashlib.sha1(signed_data).hexdigest())),
        (SIG_SHA256, TYPE_STRING, 1, cstr(hashlib.sha256(signed_data).hexdigest())),
    ]
    sig_header = header_bytes(sig_entries)

    lead_name = f"{args.name}-{args.version}-{release}".encode("utf-8")[:65]
    lead = (
        b"\xed\xab\xee\xdb"
        + struct.pack(">BB", 3, 0)
        + struct.pack(">HH", 0, 1 if arch == "x86_64" else 19 if arch == "aarch64" else 1)
        + lead_name.ljust(66, b"\0")
        + struct.pack(">HH", 1, 5)
        + b"\0" * 16
    )
    assert len(lead) == 96, len(lead)
    sig_padding = b"\0" * ((-len(sig_header)) % 8)
    out = lead + sig_header + sig_padding + main_header + compressed
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_bytes(out)
    return len(entries), len(payload), len(compressed), len(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--name", default="vyro")
    parser.add_argument("--version", required=True)
    parser.add_argument("--release", default="1")
    parser.add_argument("--arch", choices=["x86_64", "aarch64"], required=True)
    parser.add_argument("--epoch", default=os.environ.get("SOURCE_DATE_EPOCH", "0"))
    parser.add_argument("--summary", default="Desktop player for YouTube Music")
    parser.add_argument(
        "--description",
        default=(
            "An unofficial desktop app for YouTube Music with its own native "
            "audio engine and interface."
        ),
    )
    parser.add_argument("--license", default="GPL-3.0-only")
    parser.add_argument("--url", default="https://github.com/uintptr64/Vyro")
    args = parser.parse_args()
    count, payload_size, compressed_size, total = build_rpm(args)
    print(
        f"build-rpm: {args.out} ({total} bytes, {count} entries, "
        f"payload {payload_size} -> {compressed_size} gzip)"
    )


if __name__ == "__main__":
    main()
