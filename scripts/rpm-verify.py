#!/usr/bin/env python3
"""Parse, validate and optionally extract an RPM written by scripts/build-rpm.py.

Used by scripts/package.sh and the packaging tests because the build box has no rpm/rpm2cpio
installed. It checks the lead, signature and main headers, the signed size/MD5/SHA-1/SHA-256
over header+payload, payload digests, and the gzip cpio payload contents.
"""
import argparse
import gzip
import hashlib
import struct
import sys
from pathlib import Path

TYPE_INT16 = 3
TYPE_INT32 = 4
TYPE_STRING = 6
TYPE_BIN = 7
TYPE_STRING_ARRAY = 8
TYPE_I18NSTRING = 9


def parse_header(data, offset):
    start = offset
    if data[offset : offset + 4] != b"\x8e\xad\xe8\x01":
        raise ValueError("bad header magic")
    offset += 4
    if data[offset : offset + 4] != b"\0\0\0\0":
        raise ValueError("bad header reserved bytes")
    offset += 4
    nindex, hsize = struct.unpack(">II", data[offset : offset + 8])
    offset += 8
    index = []
    for _ in range(nindex):
        tag, typ, tag_offset, count = struct.unpack(">IIII", data[offset : offset + 16])
        offset += 16
        index.append((tag, typ, tag_offset, count))
    store_start = offset
    store = data[store_start : store_start + hsize]
    if len(store) != hsize:
        raise ValueError("truncated header store")
    end = store_start + hsize
    tags = {}
    for tag, typ, tag_offset, count in index:
        raw = store[tag_offset:]
        if typ == TYPE_INT32:
            value = list(struct.unpack(f">{count}I", raw[: 4 * count]))
        elif typ == TYPE_INT16:
            value = list(struct.unpack(f">{count}H", raw[: 2 * count]))
        elif typ in (TYPE_STRING, TYPE_I18NSTRING):
            text = raw.split(b"\0", 1)[0].decode("utf-8", "replace")
            value = text
        elif typ == TYPE_STRING_ARRAY:
            parts = raw.split(b"\0")
            value = [part.decode("utf-8", "replace") for part in parts[:count]]
        elif typ == TYPE_BIN:
            value = raw[:count]
        else:
            value = raw[:count]
        tags[tag] = (typ, count, value)
    return tags, data[start:end], end


def cpio_entries(payload):
    offset = 0
    entries = []
    while True:
        if payload[offset : offset + 6] != b"070701":
            raise ValueError(f"bad cpio magic at {offset}")
        fields = [
            int(payload[offset + 6 + i * 8 : offset + 6 + (i + 1) * 8], 16)
            for i in range(13)
        ]
        name_len = fields[11]
        file_size = fields[6]
        mode = fields[1]
        name_start = offset + 110
        name = payload[name_start : name_start + name_len - 1].decode("utf-8")
        offset = name_start + name_len
        offset += (-offset) % 4
        data = payload[offset : offset + file_size]
        offset += file_size
        offset += (-offset) % 4
        if name == "TRAILER!!!":
            break
        entries.append((name, mode, data))
    return entries


def get(tags, tag, label):
    if tag not in tags:
        raise ValueError(f"missing RPM tag {label} ({tag})")
    return tags[tag][2]


def verify(path, extract_dir=None, expectations=None):
    data = Path(path).read_bytes()
    if len(data) < 96:
        raise ValueError("file too short for RPM lead")
    if data[:4] != b"\xed\xab\xee\xdb":
        raise ValueError("bad RPM lead magic")
    sig_tags, sig_raw, offset = parse_header(data, 96)
    offset += (-offset) % 8
    main_tags, main_raw, offset = parse_header(data, offset)
    payload = data[offset:]
    signed = main_raw + payload

    if get(sig_tags, 1000, "sig size")[0] != len(signed):
        raise ValueError("signature size mismatch")
    if get(sig_tags, 1004, "sig md5") != hashlib.md5(signed).digest():
        raise ValueError("signature md5 mismatch")
    if get(sig_tags, 269, "sig sha1") != hashlib.sha1(signed).hexdigest():
        raise ValueError("signature sha1 mismatch")
    if get(sig_tags, 273, "sig sha256") != hashlib.sha256(signed).hexdigest():
        raise ValueError("signature sha256 mismatch")

    if get(main_tags, 1124, "payload format") != "cpio":
        raise ValueError("payload format is not cpio")
    if get(main_tags, 1125, "payload compressor") != "gzip":
        raise ValueError("payload compressor is not gzip")
    if get(main_tags, 5011, "payload digest") != hashlib.sha256(payload).hexdigest():
        raise ValueError("payload digest mismatch")

    uncompressed = gzip.decompress(payload)
    entries = cpio_entries(uncompressed)
    names = [name for name, _mode, _data in entries]

    # Check header file list against the payload digests.
    dirnames = get(main_tags, 1118, "dirnames")
    basenames = get(main_tags, 1117, "basenames")
    dirindexes = get(main_tags, 1116, "dirindexes")
    digests = get(main_tags, 1035, "filedigests")
    expected_paths = [
        dirnames[dirindexes[i]] + basenames[i] for i in range(len(basenames))
    ]
    payload_by_name = {}
    for name, mode, body in entries:
        rel = name[2:] if name.startswith("./") else name.lstrip("/")
        payload_by_name["/" + rel] = (mode, body)
    for i, expected_path in enumerate(expected_paths):
        if expected_path not in payload_by_name:
            raise ValueError(f"payload missing header path {expected_path}")
        mode, body = payload_by_name[expected_path]
        if mode & 0o170000 == 0o100000:
            actual = hashlib.sha256(body).hexdigest()
            if actual != digests[i]:
                raise ValueError(f"digest mismatch for {expected_path}")
    if len(entries) != len(expected_paths):
        raise ValueError(f"payload has {len(entries)} entries, header has {len(expected_paths)}")

    tags = {
        "name": get(main_tags, 1000, "name"),
        "version": get(main_tags, 1001, "version"),
        "release": get(main_tags, 1002, "release"),
        "arch": get(main_tags, 1022, "arch"),
        "summary": get(main_tags, 1004, "summary"),
        "license": get(main_tags, 1014, "license"),
        "url": get(main_tags, 1020, "url"),
        "payloadformat": get(main_tags, 1124, "payload format"),
        "payloadcompressor": get(main_tags, 1125, "payload compressor"),
    }
    for item in expectations or []:
        key, _, want = item.partition("=")
        if key not in tags:
            raise ValueError(f"unknown expectation tag {key}")
        if tags[key] != want:
            raise ValueError(f"{key} is {tags[key]!r}, expected {want!r}")

    if extract_dir:
        root = Path(extract_dir)
        for name, mode, body in entries:
            rel = name[2:] if name.startswith("./") else name
            if rel.startswith("/") or ".." in Path(rel).parts:
                raise ValueError(f"unsafe payload path {name}")
            dest = root / rel
            if mode & 0o170000 == 0o040000:
                dest.mkdir(parents=True, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(body)
                dest.chmod(mode & 0o7777)
    return tags, entries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rpm")
    parser.add_argument("--extract")
    parser.add_argument("--expect", action="append", default=[])
    args = parser.parse_args()
    try:
        tags, entries = verify(args.rpm, args.extract, args.expect)
    except Exception as error:  # noqa: BLE001
        print(f"rpm-verify: {error}", file=sys.stderr)
        return 1
    print(
        "rpm-verify: ok "
        + " ".join(f"{key}={value}" for key, value in tags.items())
        + f" entries={len(entries)}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
