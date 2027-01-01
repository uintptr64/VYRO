#!/bin/sh
# Comparison sheet: our painter before and after, and Chromium (Skia + FreeType
# here; no DirectWrite) drawing the same text and pictures.
# usage: tools/sharp-sheet.sh [OUT_DIR]   (CHROMIUM=path to override)
set -eu
cd "$(dirname "$0")/.."
out=${1:-./shots/sharp}
chromium=${CHROMIUM:-$(ls -d "$HOME"/.cache/ms-playwright/chromium_headless_shell-*/chrome-headless-shell-linux*/chrome-headless-shell | tail -1)}
mkdir -p "$out"
cargo run -q -p ytm-host --example sharp_sheet -- render "$out"
for percent in 100 125 150; do
    scale=$(awk "BEGIN { print $percent / 100 }")
    "$chromium" --headless --no-sandbox --disable-gpu --hide-scrollbars --disable-lcd-antialiasing \
        --allow-file-access-from-files --force-device-scale-factor="$scale" \
        --window-size=440,560 --screenshot="$out/reference-$percent.png" \
        "file://$out/reference.html" >/dev/null 2>&1
done
cargo run -q -p ytm-host --example sharp_sheet -- compose "$out"
ls "$out"
