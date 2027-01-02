#!/usr/bin/env bash
# Tests for the rootless RPM builder (F401), publisher metadata/script (F402),
# build requirements (F409) and local build matrix (F408). No network, no root,
# no compilation.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/vyro-packaging-test.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); printf '  PASS  %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n' "$*" >&2; }
check() { local d="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$d"; else bad "$d"; fi; }

# --- F401: rootless RPM builder + verifier ---------------------------------
printf '[F401 rpm]\n'
mkdir -p "$WORK/root/usr/bin" "$WORK/root/usr/share/applications"
printf '#!/bin/sh\necho hi\n' > "$WORK/root/usr/bin/vyro"
chmod 755 "$WORK/root/usr/bin/vyro"
printf '[Desktop Entry]\nType=Application\n' > "$WORK/root/usr/share/applications/vyro.desktop"
SOURCE_DATE_EPOCH=1700000000 python3 "$ROOT/scripts/build-rpm.py" \
    --root "$WORK/root" --out "$WORK/one.rpm" --version 0.1.0 --arch x86_64 >/dev/null
SOURCE_DATE_EPOCH=1700000000 python3 "$ROOT/scripts/build-rpm.py" \
    --root "$WORK/root" --out "$WORK/two.rpm" --version 0.1.0 --arch x86_64 >/dev/null
check "rpm build is reproducible" cmp -s "$WORK/one.rpm" "$WORK/two.rpm"
check "rpm verifies and extracts" python3 "$ROOT/scripts/rpm-verify.py" \
    "$WORK/one.rpm" --extract "$WORK/rpm-out" \
    --expect name=vyro --expect version=0.1.0 --expect arch=x86_64 \
    --expect license=GPL-3.0-only --expect payloadformat=cpio --expect payloadcompressor=gzip
check "rpm extracted binary matches" cmp -s \
    "$WORK/root/usr/bin/vyro" "$WORK/rpm-out/usr/bin/vyro"
check "rpm extracted binary keeps executable mode" test -x "$WORK/rpm-out/usr/bin/vyro"
SOURCE_DATE_EPOCH=1700000000 python3 "$ROOT/scripts/build-rpm.py" \
    --root "$WORK/root" --out "$WORK/arm.rpm" --version 0.1.0 --arch aarch64 >/dev/null
check "rpm arm64 arch tag" python3 "$ROOT/scripts/rpm-verify.py" \
    "$WORK/arm.rpm" --expect arch=aarch64
check "package.sh builds and validates rpm" grep -q 'rpm-verify.py' "$ROOT/scripts/package.sh"

# --- F402: publisher metadata + local release bundle ------------------------
printf '[F402 publisher]\n'
check "publisher metadata names the product and feed format" python3 - "$ROOT/packaging/publisher.json" <<'PY'
import json, sys
p = json.load(open(sys.argv[1], encoding="utf-8"))
assert p["product"] == "vyro"
assert p["feed"]["manifestFormat"] == "vyro-update-v1"
assert p["feed"]["signature"] == "ed25519"
assert "linux" in p["artifactPatterns"] and "windows" in p["artifactPatterns"]
PY
mkdir -p "$WORK/artifacts"
printf 'deb' > "$WORK/artifacts/vyro_0.1.0_amd64.deb"
printf 'rpm' > "$WORK/artifacts/vyro-0.1.0-1.x86_64.rpm"
printf 'zipdata' > "$WORK/artifacts/vyro-0.1.0-windows-x64.zip"
openssl genpkey -algorithm ED25519 -out "$WORK/key.pem" >/dev/null 2>&1
check "publish-local writes release + signed manifest" python3 "$ROOT/scripts/publish-local.py" \
    --artifacts "$WORK/artifacts" --out "$WORK/release" --version 0.1.0 \
    --commit 0123456789abcdef --branch main --build-date 2026-01-01T00:00:00Z \
    --key "$WORK/key.pem" --base-url https://updates.example.test/ytmd --notes "test notes"
check "release.json lists all artifacts" python3 - "$WORK/release/release.json" <<'PY'
import json, sys
r = json.load(open(sys.argv[1], encoding="utf-8"))
assert r["product"] == "vyro" and r["localOnly"] is True
assert {a["kind"] for a in r["artifacts"]} == {"deb", "rpm", "zip"}
assert r["updateManifest"] == "update-manifest.json"
assert r["version"] == "0.1.0" and r["commit"] == "0123456789abcdef"
PY
check "SHA256SUMS covers every artifact" test "$(wc -l < "$WORK/release/SHA256SUMS")" -eq 3
python3 - "$WORK/release/update-manifest.json" "$WORK/payload" "$WORK/sig" <<'PY'
import json, pathlib, sys
m = json.loads(pathlib.Path(sys.argv[1]).read_text())
payload = "\n".join(["vyro-update-v1", m["product"], m["version"], m["sha256"], m["url"]])
pathlib.Path(sys.argv[2]).write_text(payload)
pathlib.Path(sys.argv[3]).write_bytes(bytes.fromhex(m["signature"]))
PY
openssl pkey -in "$WORK/key.pem" -pubout -out "$WORK/pub.pem" >/dev/null 2>&1
check "update manifest signature verifies with the key" openssl pkeyutl -verify -rawin \
    -pubin -inkey "$WORK/pub.pem" -in "$WORK/payload" -sigfile "$WORK/sig"

# --- GitHub Releases helper (public repo uintptr64/Vyro) -------------------
printf '[GitHub release helper]\n'
mkdir -p "$WORK/gh-artifacts"
printf 'setup' > "$WORK/gh-artifacts/VYRO-0.8.5-windows-x64-setup.exe"
printf 'portable-zip' > "$WORK/gh-artifacts/VYRO-0.8.5-windows-x64-portable.zip"
check "github-release dry-run writes SHA256SUMS + signed manifest" bash -c \
    "python3 '$ROOT/scripts/github-release.py' --artifacts '$WORK/gh-artifacts' --version 0.8.5 --key '$WORK/key.pem' --notes 'Vyro 0.8.5' --dry-run > '$WORK/gh-plan.txt'"
check "github-release SHA256SUMS covers setup and portable" test \
    "$(wc -l < "$WORK/gh-artifacts/SHA256SUMS")" -eq 2
check "github-release plan targets the public repo and tag" bash -c \
    "grep -q 'gh release create v0.8.5 --repo uintptr64/Vyro' '$WORK/gh-plan.txt' && grep -q 'VYRO-0.8.5-windows-x64-setup.exe' '$WORK/gh-plan.txt' && grep -q 'VYRO-0.8.5-windows-x64-portable.zip' '$WORK/gh-plan.txt' && grep -q 'update-manifest.json' '$WORK/gh-plan.txt'"
python3 - "$WORK/gh-artifacts/update-manifest.json" "$WORK/gh-payload" "$WORK/gh-sig" <<'PY'
import json, pathlib, sys
m = json.loads(pathlib.Path(sys.argv[1]).read_text())
assert m["product"] == "vyro" and m["version"] == "0.8.5"
assert m["url"].startswith("https://github.com/uintptr64/Vyro/releases/download/v0.8.5/")
payload = "\n".join(["vyro-update-v1", m["product"], m["version"], m["sha256"], m["url"]])
pathlib.Path(sys.argv[2]).write_text(payload)
pathlib.Path(sys.argv[3]).write_bytes(bytes.fromhex(m["signature"]))
PY
check "github-release manifest signature verifies with the key" openssl pkeyutl -verify -rawin \
    -pubin -inkey "$WORK/pub.pem" -in "$WORK/gh-payload" -sigfile "$WORK/gh-sig"

# --- F409: build requirements -------------------------------------------------
printf '[F409 build requirements]\n'
for pkg in libwebkit2gtk-4.1-dev libgtk-3-dev libgstreamer1.0-dev \
           libgstreamer-plugins-base1.0-dev libdbus-1-dev pkg-config; do
    check "apt build requirement $pkg documented" grep -qx "$pkg" \
        "$ROOT/packaging/linux/build-requirements.txt"
    check "BUILDING.md names $pkg" grep -q "$pkg" "$ROOT/docs/BUILDING.md"
done
check "Fedora build requirements file exists" grep -qx "webkit2gtk4.1-devel" \
    "$ROOT/packaging/linux/build-requirements-rpm.txt"

# --- F408: local-only build matrix -------------------------------------------
printf '[F408 build matrix]\n'
"$ROOT/scripts/build-matrix.sh" --dry-run > "$WORK/matrix.txt"
for row in linux-x64 linux-arm64 windows-x64 windows-arm64 macos-x64 macos-arm64; do
    check "matrix lists $row" grep -q "target=$row" "$WORK/matrix.txt"
done
check "matrix lists fmt, clippy, test and package steps" bash -c \
    "grep -q 'cargo fmt --all' '$WORK/matrix.txt' && grep -q 'cargo clippy --workspace --all-targets -- -D warnings' '$WORK/matrix.txt' && grep -q 'cargo test --workspace' '$WORK/matrix.txt' && grep -q 'package=' '$WORK/matrix.txt'"
if grep -q '\.github/workflows' "$ROOT/scripts/build-matrix.sh"; then
    bad "build-matrix references a hosted workflow"
else
    ok "build-matrix is local-only (no .github/workflows reference)"
fi

printf '\npackaging tests: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" = 0 ]
