#!/usr/bin/env python3
"""Assemble a local release directory from already-built package artifacts (F402).

This is the native rewrite's publisher equivalent: it never talks to GitHub or any
network service and does not create a workflow. It copies the artifacts into an output
directory, writes SHA256SUMS and release.json from packaging/publisher.json, and (when
an Ed25519 key and feed base URL are supplied) writes a signed update-manifest.json in
the `vyro-update-v1` format ytm-update verifies.

Usage:
  scripts/publish-local.py --artifacts DIR --out DIR --version VER
      [--commit HASH] [--branch NAME] [--build-date ISO]
      [--key ed25519-private.pem --base-url https://updates.example.test/ytmd]
      [--manifest-asset NAME] [--notes TEXT]
"""
import argparse
import binascii
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def artifact_kind(name: str) -> str:
    if name.endswith(".deb"):
        return "deb"
    if name.endswith(".rpm"):
        return "rpm"
    if name.endswith(".tar.gz"):
        return "tar.gz"
    if name.endswith(".AppImage"):
        return "AppImage"
    if name.endswith(".zip"):
        return "zip"
    if name.endswith(".exe"):
        return "exe"
    return "file"


def sign_manifest(manifest: dict, key_path: Path, base_url: str) -> dict:
    payload = "\n".join(
        [
            "vyro-update-v1",
            manifest["product"],
            manifest["version"],
            manifest["sha256"],
            manifest["url"],
        ]
    )
    with tempfile.TemporaryDirectory(prefix="vyro-publish-") as temp:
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
            raise SystemExit(f"publish-local: openssl signing failed: {result.stderr.strip()}")
        signature = sig_path.read_bytes()
    if len(signature) != 64:
        raise SystemExit(
            f"publish-local: expected a 64-byte Ed25519 signature, got {len(signature)} bytes"
        )
    manifest["signature"] = binascii.hexlify(signature).decode("ascii")
    return manifest


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--commit", default="unknown")
    parser.add_argument("--branch", default="unknown")
    parser.add_argument("--build-date", default="unknown")
    parser.add_argument("--key")
    parser.add_argument("--base-url")
    parser.add_argument("--manifest-asset")
    parser.add_argument("--notes", default="")
    args = parser.parse_args()

    artifacts_dir = Path(args.artifacts)
    if not artifacts_dir.is_dir():
        raise SystemExit(f"publish-local: artifacts directory not found: {artifacts_dir}")
    publisher = json.loads((ROOT / "packaging" / "publisher.json").read_text(encoding="utf-8"))
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    names = sorted(
        path.name
        for path in artifacts_dir.iterdir()
        if path.is_file()
        and path.name not in {"SHA256SUMS", "release.json", "update-manifest.json"}
    )
    if not names:
        raise SystemExit(f"publish-local: no artifacts in {artifacts_dir}")

    artifacts = []
    sums = []
    for name in names:
        source = artifacts_dir / name
        destination = out / name
        if source.resolve() != destination.resolve():
            shutil.copy2(source, destination)
        digest = sha256(destination)
        size = destination.stat().st_size
        artifacts.append(
            {
                "name": name,
                "kind": artifact_kind(name),
                "sha256": digest,
                "size": size,
            }
        )
        sums.append(f"{digest}  {name}")

    (out / "SHA256SUMS").write_text("\n".join(sums) + "\n", encoding="utf-8")

    manifest_name = None
    if args.key or args.base_url or args.manifest_asset:
        if not (args.key and args.base_url):
            raise SystemExit(
                "publish-local: signing a manifest needs both --key and --base-url"
            )
        key_path = Path(args.key)
        if not key_path.is_file():
            raise SystemExit(f"publish-local: signing key not found: {key_path}")
        asset_name = args.manifest_asset
        if asset_name is None:
            zips = [item for item in artifacts if item["name"].endswith(".zip")]
            if not zips:
                raise SystemExit(
                    "publish-local: no .zip update archive found; pass --manifest-asset"
                )
            asset_name = zips[0]["name"]
        asset = next((item for item in artifacts if item["name"] == asset_name), None)
        if asset is None:
            raise SystemExit(f"publish-local: manifest asset {asset_name!r} is not an artifact")
        url = f"{args.base_url.rstrip('/')}/{asset['name']}"
        manifest = {
            "version": args.version,
            "name": args.version,
            "notes": args.notes or f"Vyro {args.version}",
            "pub_date": "" if args.build_date == "unknown" else args.build_date,
            "url": url,
            "sha256": asset["sha256"],
            "size": asset["size"],
            "product": publisher["product"],
            "signature": None,
        }
        manifest = sign_manifest(manifest, key_path, args.base_url)
        (out / "update-manifest.json").write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        manifest_name = "update-manifest.json"

    release = {
        "schema": publisher["schema"],
        "product": publisher["product"],
        "displayName": publisher["displayName"],
        "publisher": publisher["publisher"],
        "maintainer": publisher["maintainer"],
        "repository": publisher["repository"],
        "homepage": publisher["homepage"],
        "license": publisher["license"],
        "version": args.version,
        "commit": args.commit,
        "branch": args.branch,
        "buildDate": args.build_date,
        "artifacts": artifacts,
        "updateManifest": manifest_name,
        "localOnly": True,
    }
    (out / "release.json").write_text(
        json.dumps(release, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(
        f"publish-local: wrote {len(artifacts)} artifacts and release.json to {out}"
        + (f" with {manifest_name}" if manifest_name else "")
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
