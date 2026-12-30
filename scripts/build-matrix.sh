#!/usr/bin/env bash
# scripts/build-matrix.sh — local-only equivalent of the original CI build matrix (F408).
#
# The repository deliberately has no Rust GitHub workflow: this script describes the
# six platform/architecture rows and runs the checks for the current host locally. It
# never contacts or publishes to GitHub.
#
# Usage:
#   scripts/build-matrix.sh --dry-run          print the six rows and their steps
#   scripts/build-matrix.sh                    run fmt/clippy/tests/Windows cross-build (+ package on Linux)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DRY_RUN=0

usage() {
    sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) usage ;;
        *) echo "build-matrix: unknown argument: $1" >&2; exit 2 ;;
    esac
done

# name | rust target | OS | package arch | packaging entry point
ROWS=(
    "linux-x64|x86_64-unknown-linux-gnu|linux|amd64|scripts/package.sh"
    "linux-arm64|aarch64-unknown-linux-gnu|linux|arm64|scripts/package.sh"
    "windows-x64|x86_64-pc-windows-msvc|windows|x64|packaging/windows/vyro.nsi"
    "windows-arm64|aarch64-pc-windows-msvc|windows|arm64|packaging/windows/vyro.nsi"
    "macos-x64|x86_64-apple-darwin|macos|x64|packaging/macos/build-app-bundle.sh"
    "macos-arm64|aarch64-apple-darwin|macos|arm64|packaging/macos/build-app-bundle.sh"
)

print_row() {
    local row="$1" name triple os arch package
    IFS='|' read -r name triple os arch package <<<"$row"
    printf 'target=%-13s triple=%-28s os=%-7s arch=%-5s package=%s\n' "$name" "$triple" "$os" "$arch" "$package"
    printf '  fmt:     cargo fmt --all -- --check\n'
    printf '  lint:    cargo clippy --workspace --all-targets -- -D warnings\n'
    printf '  test:    cargo test --workspace\n'
    printf '  win-x64: cargo build --release --target x86_64-pc-windows-gnu -p ytm-app\n'
    printf '  package: %s\n' "$package"
}

if [ "$DRY_RUN" = 1 ]; then
    echo "build-matrix: local-only matrix (no hosted workflow):"
    for row in "${ROWS[@]}"; do print_row "$row"; done
    exit 0
fi

host_os="$(uname -s)"
host_arch="$(uname -m)"
case "$host_os:$host_arch" in
    Linux:x86_64) host_row="linux-x64" ;;
    Linux:aarch64|Linux:arm64) host_row="linux-arm64" ;;
    Darwin:x86_64) host_row="macos-x64" ;;
    Darwin:arm64) host_row="macos-arm64" ;;
    *) host_row="" ;;
esac
if [ -z "$host_row" ]; then
    echo "build-matrix: unsupported host $host_os/$host_arch" >&2
    exit 1
fi

echo "build-matrix: host row $host_row"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Windows is the shipping target: the gate must also compile it when the target is installed.
if [ "$host_os" = "Linux" ] && rustup target list --installed 2>/dev/null | grep -qx x86_64-pc-windows-gnu; then
    echo "build-matrix: windows-x64 cross-build check"
    cargo build --release --target x86_64-pc-windows-gnu -p ytm-app
fi

case "$host_row" in
    linux-x64|linux-arm64)
        BIN="$ROOT/target/release/vyro"
        if [ -f "$BIN" ]; then
            "$ROOT/scripts/package.sh" --binary "$BIN" --out "$ROOT/dist/matrix" --skip-appimage
        else
            echo "build-matrix: skip packaging: $BIN not present locally (run a release build first)"
        fi
        ;;
    macos-x64|macos-arm64)
        BIN="$ROOT/target/release/vyro"
        if [ -f "$BIN" ]; then
            "$ROOT/packaging/macos/build-app-bundle.sh" "$BIN" "$ROOT/dist/matrix"
        else
            echo "build-matrix: skip packaging: $BIN not present locally"
        fi
        ;;
esac

for row in "${ROWS[@]}"; do
    IFS='|' read -r name _triple os _arch _package <<<"$row"
    if [ "$name" = "$host_row" ]; then continue; fi
    if [ "$os" = "windows" ] || [ "$os" = "macos" ] || [ "$name" != "$host_row" ]; then
        echo "build-matrix: skip $name (cross-OS target; run on that OS or a configured cross toolchain)"
    fi
done
echo "build-matrix: done for $host_row"
