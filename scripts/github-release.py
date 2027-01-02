#!/usr/bin/env python3
"""Publish a Vyro release to the public GitHub repository uintptr64/Vyro.

Builds SHA256SUMS (and, when --key is given, the Ed25519-signed update-manifest.json
that ytm-update verifies) and calls `gh release create` with the Windows setup exe,
portable zip and generated files. The app reads releases from this public repository
without any token; `gh` still needs whatever auth the publisher uses.

Usage:
  scripts/github-release.py --artifacts dist --version 0.7.2 \
      [--repo uintptr64/Vyro] [--tag v0.7.2] [--notes TEXT | --notes-file FILE] \
      [--key ed25519-private.pem] [--draft] [--prerelease] [--dry-run]

`--dry-run` writes the generated SHA256SUMS / update-manifest.json next to the
artifacts and prints the gh command without uploading anything.
"""
import argparse
import binascii
import datetime
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REPO = "uintptr64/Vyro"
PRODUCT = "vyro"


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def workspace_version() -> str:
    import tomllib

    with (ROOT / "Cargo.toml").open("rb") as manifest:
        return tomllib.load(manifest)["workspace"]["package"]["version"]


def sign_manifest(manifest: dict, key_path: Path) -> dict:
    payload = "\n".join(
        [
            "vyro-update-v1",
            manifest["product"],
            manifest["version"],
            manifest["sha256"],
            manifest["url"],
        ]
    )
    with tempfile.TemporaryDirectory(prefix="vyro-release-") as temp:
        payload_path = Path(temp) / "payload"
        sig_path = Path(temp) / "sig"
        payload_path.write_bytes(payload.encode("utf-8"))
        result = subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-sign",
                "-rawin",
                "-inkey",
                str(key_path),
                "-in",
                str(payload_path),
                "-out",
                str(sig_path),
            ],
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            raise SystemExit(f"github-release: openssl signing failed: {result.stderr.strip()}")
        signature = sig_path.read_bytes()
    if len(signature) != 64:
        raise SystemExit(
            f"github-release: expected a 64-byte Ed25519 signature, got {len(signature)} bytes"
        )
    manifest["signature"] = binascii.hexlify(signature).decode("ascii")
    return manifest


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", required=True, help="directory with built Windows artifacts")
    parser.add_argument("--version", default=None, help="release version (default: Cargo.toml)")
    parser.add_argument("--repo", default=DEFAULT_REPO)
    parser.add_argument("--tag", default=None, help="release tag (default: v<version>)")
    parser.add_argument("--notes", default=None)
    parser.add_argument("--notes-file", default=None)
    parser.add_argument("--key", default=None, help="Ed25519 private PEM for update-manifest.json")
    parser.add_argument("--draft", action="store_true")
    parser.add_argument("--prerelease", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()

    version = args.version or workspace_version()
    tag = args.tag or f"v{version}"
    if tag not in (f"v{version}", version):
        raise SystemExit(f"github-release: tag {tag!r} does not match version {version!r}")

    artifacts_dir = Path(args.artifacts)
    if not artifacts_dir.is_dir():
        raise SystemExit(f"github-release: artifacts directory not found: {artifacts_dir}")

    portable_name = f"VYRO-{version}-windows-x64-portable.zip"
    setup_name = f"VYRO-{version}-windows-x64-setup.exe"
    portable = artifacts_dir / portable_name
    setup = artifacts_dir / setup_name
    for path in (portable, setup):
        if not path.is_file():
            raise SystemExit(f"github-release: missing release artifact: {path}")

    release_assets = [setup, portable]
    sums = [f"{sha256(path)}  {path.name}" for path in release_assets]
    (artifacts_dir / "SHA256SUMS").write_text("\n".join(sums) + "\n", encoding="utf-8")
    assets = [setup, portable, artifacts_dir / "SHA256SUMS"]

    if args.key:
        key_path = Path(args.key)
        if not key_path.is_file():
            raise SystemExit(f"github-release: signing key not found: {key_path}")
        notes = args.notes
        if notes is None and args.notes_file:
            notes = Path(args.notes_file).read_text(encoding="utf-8")
        if notes is None:
            notes = f"Vyro {version}"
        epoch = int(datetime.datetime.now(datetime.timezone.utc).timestamp())
        manifest = {
            "version": version,
            "name": f"Vyro {version}",
            "notes": notes,
            "pub_date": datetime.datetime.fromtimestamp(epoch, datetime.timezone.utc)
            .strftime("%Y-%m-%dT%H:%M:%SZ"),
            "url": f"https://github.com/{args.repo}/releases/download/{tag}/{portable_name}",
            "sha256": sha256(portable),
            "size": portable.stat().st_size,
            "product": PRODUCT,
            "signature": None,
        }
        manifest = sign_manifest(manifest, key_path)
        manifest_path = artifacts_dir / "update-manifest.json"
        manifest_path.write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        assets.append(manifest_path)
    elif not args.dry_run:
        print(
            "github-release: no --key; publishing unsigned metadata (the app will verify the "
            "GitHub asset digest / SHA256SUMS instead of an Ed25519 manifest)",
            file=sys.stderr,
        )

    command = [
        "gh",
        "release",
        "create",
        tag,
        "--repo",
        args.repo,
        "--title",
        f"Vyro {version}",
    ]
    if args.notes_file:
        command += ["--notes-file", str(Path(args.notes_file))]
    elif args.notes is not None:
        command += ["--notes", args.notes]
    else:
        command += ["--notes", f"Vyro {version}"]
    if args.draft:
        command.append("--draft")
    if args.prerelease:
        command.append("--prerelease")
    command += [str(path) for path in assets]

    if args.dry_run:
        print("github-release: dry run; would run:")
        print("  " + " ".join(command))
        return 0

    if shutil.which("gh") is None:
        raise SystemExit("github-release: gh CLI not found on PATH")
    result = subprocess.run(command)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())
