#!/usr/bin/env bash
# UNTESTED — macOS packaging script. Linux was the only tested platform; this
# script is the configuration equivalent of the original's ZIP maker for
# darwin: it builds vyro.app (Info.plist with the ytmd:// URL scheme,
# vyro.icns, assets) and zips it. It has NOT been run on macOS.
#
# Usage: packaging/macos/build-app-bundle.sh <path-to-ytm-app-binary> <out-dir>
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN="${1:?usage: $0 <ytm-app-binary> <out-dir>}"
OUT="${2:?usage: $0 <ytm-app-binary> <out-dir>}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
APP="$OUT/vyro.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/assets/controls"
cp "$BIN" "$APP/Contents/MacOS/vyro.bin"
chmod 755 "$APP/Contents/MacOS/vyro.bin"
cp "$ROOT/packaging/macos/vyro.launcher" "$APP/Contents/MacOS/vyro"
chmod 755 "$APP/Contents/MacOS/vyro"
cp "$ROOT/packaging/macos/Info.plist" "$APP/Contents/Info.plist"
# Keep the plist version in step with the workspace version.
sed -i.bak -E "s|<string>[0-9]+\.[0-9]+\.[0-9]+</string>|<string>$VERSION</string>|g" "$APP/Contents/Info.plist"
rm -f "$APP/Contents/Info.plist.bak"
if [ -f "$ROOT/assets/icons/vyro.icns" ]; then
  cp "$ROOT/assets/icons/vyro.icns" "$APP/Contents/Resources/vyro.icns"
fi
cp "$ROOT/assets/icons/vyro.png" "$ROOT/assets/icons/vyro_white.png" \
   "$ROOT/assets/icons/vyro_black.png" "$ROOT/assets/icons/tray.ico" \
   "$ROOT/assets/icons/trayTemplate.png" "$ROOT/assets/icons/trayTemplate@2x.png" \
   "$APP/Contents/Resources/assets/"
cp "$ROOT"/assets/icons/controls/{pause,play,play-next,play-previous}-button.png \
   "$APP/Contents/Resources/assets/controls/"
cp "$ROOT/LICENSE" "$APP/Contents/Resources/LICENSE"
# WKWebView is part of macOS 11+; no WebView2 runtime is needed (Windows only).
( cd "$OUT" && zip -qry "vyro-$VERSION-macos.zip" "vyro.app" )
echo "built $APP and $OUT/vyro-$VERSION-macos.zip (UNTESTED on macOS)"
