#!/bin/sh
# Build the debug app and run the fake-backed E2E on the build machine:
#   scripts/e2e/run_farm.sh [step ids]
set -eu
cd "$(dirname "$0")/../.."
target="${CARGO_TARGET_DIR:-target}"
cargo build -q -p ytm-app
binary=$(python3 -c 'import sys; sys.path.insert(0, "scripts/e2e"); import names; print(names.APP_BINARY)')
out="$target/e2e"
rm -rf "$out"
exec timeout -k 10 900 python3 scripts/e2e/real_app.py \
    --app "$target/debug/$binary" \
    --shots-dir "$out/shots" --out-dir "$out" --steps "${1:-}"
