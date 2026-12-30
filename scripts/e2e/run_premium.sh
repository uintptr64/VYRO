#!/bin/sh
# Build the debug app, then run the signed-in Premium proof with no network:
#   scripts/e2e/run_premium.sh [step ids]
# XTOOL names the xtool helper; OUT the result folder.
set -eu
cd "$(dirname "$0")/../.."

target="${CARGO_TARGET_DIR:-target}"
out="${OUT:-$target/e2e-premium}"
xtool="${XTOOL:-$(command -v xtool || echo xtool)}"

rm -rf "$out"
mkdir -p "$out"
cargo build -q -p ytm-app
binary=$(python3 -c 'import sys; sys.path.insert(0, "scripts/e2e"); import names; print(names.APP_BINARY)')
app="$out/$binary"
cp "$target/debug/$binary" "$app"

# Loopback is all there is inside this namespace: nothing can reach YouTube.
exec bwrap --unshare-user --unshare-net --dev-bind / / \
    sh -c 'python3 scripts/e2e/no_network_check.py && exec timeout -k 10 900 python3 scripts/e2e/premium_app.py "$@"' sh \
    --app "$app" \
    ${xtool:+--xtool "$xtool"} \
    --shots-dir "$out/shots" --out-dir "$out" --steps "${1:-}"
