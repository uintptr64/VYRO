#!/usr/bin/env bash
# scripts/package.sh — build and validate the Linux packages for ytm-app.
#
# Produces, under --out (default: <repo>/dist):
#   vyro_<version>_<deb-arch>.deb
#   vyro-<version>-1.<rpm-arch>.rpm      (built without root/rpmbuild)
#   vyro-<version>-linux-<arch>.tar.gz   (portable archive)
#   vyro-<version>-<arch>.AppImage       (if appimagetool works without root)
#   packaging/SIZE-REPORT.md                      (generated size report)
#
# Tests extract every package into a temporary prefix with dpkg-deb -x /
# tar -xzf / unsquashfs; nothing is installed on the system and no sudo is used.
#
# Usage:
#   scripts/package.sh [--binary PATH] [--out DIR] [--version VER]
#                      [--arch amd64|arm64] [--skip-appimage] [--report PATH]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="vyro"
BIN_NAME="vyro.bin"
BINARY=""
OUT="$ROOT/dist"
VERSION=""
DEB_ARCH=""
APPIMAGE_ARCH=""
SKIP_APPIMAGE=0
REPORT="$ROOT/packaging/SIZE-REPORT.md"
HOST_ARCH="$(uname -m)"

die() { printf 'package.sh: %s\n' "$*" >&2; exit 1; }
note() { printf 'package.sh: %s\n' "$*"; }

usage() { sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'; exit 0; }

while [ $# -gt 0 ]; do
    case "$1" in
        --binary) BINARY="${2:?}"; shift 2 ;;
        --out) OUT="${2:?}"; shift 2 ;;
        --version) VERSION="${2:?}"; shift 2 ;;
        --arch) DEB_ARCH="${2:?}"; shift 2 ;;
        --skip-appimage) SKIP_APPIMAGE=1; shift ;;
        --report) REPORT="${2:?}"; shift 2 ;;
        -h|--help) usage ;;
        *) die "unknown argument: $1" ;;
    esac
done

[ -n "$BINARY" ] || BINARY="$ROOT/target/release/vyro"
[ -f "$BINARY" ] || die "binary not found: $BINARY (build with 'cargo build --release -p ytm-app' and pass --binary)"
[ -r "$BINARY" ] || die "binary is not readable: $BINARY"
BINARY="$(cd "$(dirname "$BINARY")" && pwd)/$(basename "$BINARY")"

if [ -z "$VERSION" ]; then
    VERSION="$(awk '/^\[workspace\.package\]/{f=1;next} /^\[/{f=0} f && /^version *=/{gsub(/"/,"",$3); print $3; exit}' "$ROOT/Cargo.toml")"
    [ -n "$VERSION" ] || die "cannot read workspace version from Cargo.toml; pass --version"
fi

case "$DEB_ARCH" in
    "") ;;
    amd64) APPIMAGE_ARCH=x86_64 ;;
    arm64) APPIMAGE_ARCH=aarch64 ;;
    *) die "unsupported --arch '$DEB_ARCH' (use amd64 or arm64)" ;;
esac

BIN_FILE_TYPE="$(file -b "$BINARY")"
if [ -z "$DEB_ARCH" ]; then
    case "$BIN_FILE_TYPE" in
        *x86-64*) DEB_ARCH=amd64; APPIMAGE_ARCH=x86_64 ;;
        *aarch64*|*"ARM aarch64"*) DEB_ARCH=arm64; APPIMAGE_ARCH=aarch64 ;;
        *) die "cannot detect package architecture from '$BIN_FILE_TYPE'; pass --arch amd64|arm64" ;;
    esac
fi
case "$DEB_ARCH" in
    amd64) APPIMAGE_ARCH=x86_64; RPM_ARCH=x86_64; BIN_ARCH_TOKEN="x86-64" ;;
    arm64) APPIMAGE_ARCH=aarch64; RPM_ARCH=aarch64; BIN_ARCH_TOKEN="aarch64" ;;
esac

SRC_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2>/dev/null || date +%s)}"
ASSETS="$ROOT/assets/icons"
LINUX="$ROOT/packaging/linux"
BIN_SHA="$(sha256sum "$BINARY" | awk '{print $1}')"
BIN_BYTES="$(stat -c %s "$BINARY")"

mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/vyro-package.XXXXXX")"
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

DEB_OUT="$OUT/${APP}_${VERSION}_${DEB_ARCH}.deb"
RPM_OUT="$OUT/${APP}-${VERSION}-1.${RPM_ARCH}.rpm"
PORTABLE_NAME="${APP}-${VERSION}-linux-${APPIMAGE_ARCH}.tar.gz"
PORTABLE_OUT="$OUT/$PORTABLE_NAME"
APPIMAGE_OUT="$OUT/${APP}-${VERSION}-${APPIMAGE_ARCH}.AppImage"
APPIMAGE_STATUS="not requested"
APPIMAGE_BYTES="0"
APPIMAGE_NOTE=""
RPM_BYTES="0"

note "binary:  $BINARY"
note "version: $VERSION  deb arch: $DEB_ARCH  appimage arch: $APPIMAGE_ARCH  sha256: $BIN_SHA"

# ---------------------------------------------------------------------------
# Shared install tree (deb and AppImage use the /usr layout)
# ---------------------------------------------------------------------------
populate_usr() {
    local prefix="$1"
    mkdir -p "$prefix/usr/bin" "$prefix/usr/lib/$APP" \
        "$prefix/usr/share/applications" \
        "$prefix/usr/share/icons/hicolor/512x512/apps" \
        "$prefix/usr/share/metainfo" \
        "$prefix/usr/share/$APP/assets/controls" \
        "$prefix/usr/share/doc/$APP"
    install -m 0755 "$LINUX/$APP.launcher" "$prefix/usr/bin/$APP"
    install -m 0755 "$BINARY" "$prefix/usr/lib/$APP/$BIN_NAME"
    install -m 0644 "$LINUX/$APP.desktop" "$prefix/usr/share/applications/$APP.desktop"
    install -m 0644 "$ASSETS/vyro.png" "$prefix/usr/share/icons/hicolor/512x512/apps/$APP.png"
    install -m 0644 "$LINUX/$APP.metainfo.xml" "$prefix/usr/share/metainfo/$APP.metainfo.xml"
    local asset
    for asset in vyro.png vyro_white.png vyro_black.png tray.ico trayTemplate.png trayTemplate@2x.png; do
        install -m 0644 "$ASSETS/$asset" "$prefix/usr/share/$APP/assets/$asset"
    done
    local control
    for control in pause play play-next play-previous; do
        install -m 0644 "$ASSETS/controls/${control}-button.png" \
            "$prefix/usr/share/$APP/assets/controls/${control}-button.png"
    done
    install -m 0644 "$LINUX/copyright" "$prefix/usr/share/doc/$APP/copyright"
    gzip -9n -c "$LINUX/changelog" > "$prefix/usr/share/doc/$APP/changelog.Debian.gz"
    chmod 0644 "$prefix/usr/share/doc/$APP/changelog.Debian.gz"
    install -m 0644 "$ROOT/LICENSE" "$prefix/usr/share/doc/$APP/LICENSE"
    install -m 0644 "$ROOT/packaging/README.md" "$prefix/usr/share/doc/$APP/README.md"
}

# ---------------------------------------------------------------------------
# .deb
# ---------------------------------------------------------------------------
DEPENDS="libwebkit2gtk-4.1-0, libgtk-3-0 | libgtk-3-0t64, gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, gstreamer1.0-libav, gstreamer1.0-pulseaudio, gstreamer1.0-alsa"

build_deb() {
    local debroot="$WORK/debroot"
    populate_usr "$debroot"
    mkdir -p "$debroot/DEBIAN"
    install -m 0755 "$LINUX/postinst" "$debroot/DEBIAN/postinst"
    install -m 0755 "$LINUX/postrm" "$debroot/DEBIAN/postrm"
    local installed_kib
    installed_kib="$(du -sk --exclude=DEBIAN "$debroot" | awk '{print $1}')"
    cat > "$debroot/DEBIAN/control" <<EOF
Package: $APP
Version: $VERSION
Section: sound
Priority: optional
Architecture: $DEB_ARCH
Installed-Size: $installed_kib
Depends: $DEPENDS
Recommends: xdg-utils
Maintainer: VYRO contributors <noreply@vyro.invalid>
Homepage: https://github.com/uintptr64/VYRO
Description: VYRO, a desktop player for YouTube Music
 An unofficial app with a native interface and its own audio engine.
 .
 Runtime dependencies include WebKitGTK 4.1
 (libwebkit2gtk-4.1-0) and the GStreamer plugins used for playback.
EOF
    ( cd "$debroot" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums )
    chmod 0644 "$debroot/DEBIAN/control" "$debroot/DEBIAN/md5sums"
    rm -f "$DEB_OUT"
    SOURCE_DATE_EPOCH="$SRC_DATE_EPOCH" dpkg-deb --root-owner-group -Zxz --build "$debroot" "$DEB_OUT" >/dev/null
    note "built $DEB_OUT ($(stat -c %s "$DEB_OUT") bytes)"
}

# ---------------------------------------------------------------------------
# .rpm (rootless, pure Python builder; validated by scripts/rpm-verify.py)
# ---------------------------------------------------------------------------
build_rpm() {
    local rpmroot="$WORK/rpmroot"
    populate_usr "$rpmroot"
    rm -f "$RPM_OUT"
    if ! python3 "$ROOT/scripts/build-rpm.py" \
            --root "$rpmroot" \
            --out "$RPM_OUT" \
            --name "$APP" \
            --version "$VERSION" \
            --release 1 \
            --arch "$RPM_ARCH" \
            --epoch "$SRC_DATE_EPOCH" \
            --summary "Desktop player for YouTube Music" \
            --license "GPL-3.0-only" \
            --url "https://github.com/uintptr64/VYRO" >/dev/null; then
        die "RPM build failed (scripts/build-rpm.py)"
    fi
    RPM_BYTES="$(stat -c %s "$RPM_OUT")"
    note "built $RPM_OUT ($RPM_BYTES bytes)"
}

# ---------------------------------------------------------------------------
# Portable .tar.gz
# ---------------------------------------------------------------------------
build_portable() {
    local stage="$WORK/portable/$APP"
    populate_usr "$WORK/portable-usr"
    mkdir -p "$stage"
    install -m 0755 "$WORK/portable-usr/usr/bin/$APP" "$stage/$APP"
    install -m 0755 "$WORK/portable-usr/usr/lib/$APP/$BIN_NAME" "$stage/$BIN_NAME"
    cp -a "$WORK/portable-usr/usr/share" "$stage/share"
    install -m 0644 "$ROOT/LICENSE" "$stage/LICENSE"
    install -m 0644 "$ROOT/packaging/README.md" "$stage/README.md"
    rm -f "$PORTABLE_OUT"
    tar --sort=name --mtime="@$SRC_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
        -C "$WORK/portable" -czf "$PORTABLE_OUT" "$APP"
    note "built $PORTABLE_OUT ($(stat -c %s "$PORTABLE_OUT") bytes)"
}

# ---------------------------------------------------------------------------
# AppImage (optional; tools must work without root)
# ---------------------------------------------------------------------------
fetch_url() {
    local url="$1" dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --connect-timeout 15 --max-time 180 -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -T 15 -O "$dest" "$url"
    else
        return 1
    fi
}

APPIMAGETOOL=""
APPIMAGETOOL_BIN_DIR=""
APPIMAGE_RUNTIME=""

ensure_appimagetool() {
    if command -v appimagetool >/dev/null 2>&1 \
        && command -v desktop-file-validate >/dev/null 2>&1 \
        && command -v mksquashfs >/dev/null 2>&1; then
        APPIMAGETOOL="appimagetool"
        return 0
    fi
    local host_tag
    case "$HOST_ARCH" in
        x86_64|amd64) host_tag=x86_64 ;;
        aarch64|arm64) host_tag=aarch64 ;;
        *) APPIMAGE_NOTE="host architecture $HOST_ARCH has no appimagetool build"; return 1 ;;
    esac
    local cache="${XDG_CACHE_HOME:-$HOME/.cache}/vyro-packaging"
    mkdir -p "$cache" || return 1
    local tool_root="$cache/appimagetool-$host_tag"
    if [ ! -x "$tool_root/squashfs-root/usr/bin/appimagetool" ]; then
        mkdir -p "$tool_root" || return 1
        if ! fetch_url "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$host_tag.AppImage" "$tool_root/appimagetool.AppImage"; then
            APPIMAGE_NOTE="could not download appimagetool-$host_tag.AppImage (offline or blocked)"; return 1
        fi
        chmod +x "$tool_root/appimagetool.AppImage"
        if ! ( cd "$tool_root" && ./appimagetool.AppImage --appimage-extract >/dev/null 2>&1 ); then
            APPIMAGE_NOTE="appimagetool AppImage could not be extracted without FUSE/root"; return 1
        fi
    fi
    local runtime="$cache/runtime-$APPIMAGE_ARCH"
    if [ ! -s "$runtime" ]; then
        if ! fetch_url "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$APPIMAGE_ARCH" "$runtime"; then
            APPIMAGE_NOTE="could not download runtime-$APPIMAGE_ARCH (offline or blocked)"; return 1
        fi
    fi
    APPIMAGETOOL="$tool_root/squashfs-root/usr/bin/appimagetool"
    APPIMAGETOOL_BIN_DIR="$tool_root/squashfs-root/usr/bin"
    APPIMAGE_RUNTIME="$runtime"
    return 0
}

build_appimage() {
    if [ "$SKIP_APPIMAGE" = 1 ]; then
        APPIMAGE_STATUS="skipped (--skip-appimage)"
        return 0
    fi
    if ! ensure_appimagetool; then
        APPIMAGE_STATUS="skipped (${APPIMAGE_NOTE:-appimagetool unavailable})"
        note "AppImage skipped: ${APPIMAGE_NOTE:-appimagetool unavailable}"
        return 0
    fi
    local appdir="$WORK/AppDir"
    populate_usr "$appdir"
    install -m 0755 /dev/stdin "$appdir/AppRun" <<'EOF'
#!/bin/sh
HERE="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
exec "$HERE/usr/bin/vyro" "$@"
EOF
    install -m 0644 "$LINUX/$APP.desktop" "$appdir/$APP.desktop"
    install -m 0644 "$ASSETS/vyro.png" "$appdir/$APP.png"
    install -m 0644 "$ASSETS/vyro.png" "$appdir/.DirIcon"
    local log="$WORK/appimagetool.log"
    local path_prefix="$PATH"
    [ -n "$APPIMAGETOOL_BIN_DIR" ] && path_prefix="$APPIMAGETOOL_BIN_DIR:$PATH"
    local runtime_args=()
    [ -n "$APPIMAGE_RUNTIME" ] && runtime_args=(--runtime-file "$APPIMAGE_RUNTIME")
    rm -f "$APPIMAGE_OUT"
    if PATH="$path_prefix" ARCH="$APPIMAGE_ARCH" "$APPIMAGETOOL" --no-appstream \
            "${runtime_args[@]}" --comp zstd "$appdir" "$APPIMAGE_OUT" >"$log" 2>&1 \
            && [ -f "$APPIMAGE_OUT" ]; then
        APPIMAGE_STATUS="built"
        APPIMAGE_BYTES="$(stat -c %s "$APPIMAGE_OUT")"
        note "built $APPIMAGE_OUT ($APPIMAGE_BYTES bytes)"
    else
        APPIMAGE_STATUS="skipped (appimagetool failed; see log)"
        APPIMAGE_NOTE="appimagetool failed: $(tail -n 3 "$log" | tr '\n' ' ')"
        note "AppImage skipped: appimagetool failed"
        tail -n 5 "$log" >&2 || true
        rm -f "$APPIMAGE_OUT"
    fi
}

# ---------------------------------------------------------------------------
# Tests (extract into a temporary prefix; never install)
# ---------------------------------------------------------------------------
FAILED=0
PASS_COUNT=0
FAIL_COUNT=0
ok()   { PASS_COUNT=$((PASS_COUNT + 1)); printf '  PASS  %s\n' "$*"; }
bad()  { FAIL_COUNT=$((FAIL_COUNT + 1)); FAILED=1; printf '  FAIL  %s\n' "$*" >&2; }
check() { local desc="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$desc"; else bad "$desc"; fi; }

expect_file() { [ -f "$1" ] && ok "file exists: ${1#$2/}" || bad "missing file: $1"; }
expect_exec() { [ -x "$1" ] && ok "executable: ${1#$2/}" || bad "not executable: $1"; }

validate_desktop() {
    local file="$1" icon_path="$2" label="$3"
    [ -f "$file" ] || { bad "$label desktop file missing"; return; }
    local line
    for key in Type Name Exec Icon Categories MimeType; do
        if grep -q "^$key=" "$file"; then ok "$label desktop has $key"; else bad "$label desktop missing $key"; fi
    done
    line="$(grep -m1 '^Type=' "$file" || true)"
    [ "$line" = "Type=Application" ] && ok "$label Type=Application" || bad "$label Type is '$line'"
    line="$(grep -m1 '^Exec=' "$file" || true)"
    case "$line" in
        "Exec=$APP "*) ok "$label Exec starts with $APP" ;;
        *) bad "$label Exec is '$line'" ;;
    esac
    case "$line" in
        *%U*|*%u*) ok "$label Exec has a URL field code" ;;
        *) bad "$label Exec lacks %U/%u" ;;
    esac
    line="$(grep -m1 '^MimeType=' "$file" || true)"
    case "$line" in
        *x-scheme-handler/ytmd\;*) ok "$label MimeType declares x-scheme-handler/ytmd" ;;
        *) bad "$label MimeType is '$line'" ;;
    esac
    line="$(grep -m1 '^Icon=' "$file" || true)"
    [ "$line" = "Icon=$APP" ] && ok "$label Icon=$APP" || bad "$label Icon is '$line'"
    [ -f "$icon_path" ] && ok "$label icon file exists" || bad "$label icon missing at $icon_path"
    local validator=""
    if command -v desktop-file-validate >/dev/null 2>&1; then
        validator="desktop-file-validate"
    else
        local host_tag=""
        case "$HOST_ARCH" in
            x86_64|amd64) host_tag=x86_64 ;;
            aarch64|arm64) host_tag=aarch64 ;;
        esac
        local cached="${XDG_CACHE_HOME:-$HOME/.cache}/vyro-packaging/appimagetool-$host_tag/squashfs-root/usr/bin/desktop-file-validate"
        [ -n "$host_tag" ] && [ -x "$cached" ] && validator="$cached"
    fi
    if [ -n "$validator" ]; then
        if "$validator" "$file" >/dev/null 2>&1; then ok "$label desktop-file-validate"; else bad "$label desktop-file-validate failed"; fi
    else
        printf '  note  desktop-file-validate not installed; structural desktop checks used\n'
    fi
}

validate_launcher() {
    local launcher="$1" label="$2"
    if sh -n "$launcher"; then ok "$label launcher sh -n"; else bad "$label launcher syntax"; fi
    local t="$WORK/launcher-test-$label"
    rm -rf "$t"; mkdir -p "$t/home" "$t/xdg" "$t/inst/usr/bin" "$t/inst/usr/lib/$APP" "$t/port"
    install -m 0755 "$launcher" "$t/inst/usr/bin/$APP"
    cat > "$t/inst/usr/lib/$APP/$BIN_NAME" <<'EOF'
#!/bin/sh
printf '%s|%s\n' "${YTMD_USER_DATA:-}" "$*"
EOF
    chmod 755 "$t/inst/usr/lib/$APP/$BIN_NAME"
    local got want
    got="$(env -u YTMD_USER_DATA -u XDG_CONFIG_HOME HOME="$t/home" "$t/inst/usr/bin/$APP" --version "a b")"
    want="|--version a b"
    [ "$got" = "$want" ] && ok "$label launcher leaves the data folder to the app" || bad "$label launcher installed default: got '$got' want '$want'"
    got="$(env -u YTMD_USER_DATA XDG_CONFIG_HOME="$t/xdg" HOME="$t/home" "$t/inst/usr/bin/$APP" --print-config-path)"
    want="|--print-config-path"
    [ "$got" = "$want" ] && ok "$label launcher sets nothing with XDG_CONFIG_HOME" || bad "$label launcher XDG: got '$got' want '$want'"
    got="$(env YTMD_USER_DATA="$t/custom" HOME="$t/home" "$t/inst/usr/bin/$APP" x)"
    want="$t/custom|x"
    [ "$got" = "$want" ] && ok "$label launcher honours explicit YTMD_USER_DATA" || bad "$label launcher explicit: got '$got' want '$want'"
    case "$want" in *"YouTube Music Desktop App"*) bad "$label launcher collides with the old app config dir" ;; *) ok "$label launcher isolates config from the old app dir" ;; esac
    # Portable layout: launcher + bin next to each other.
    install -m 0755 "$launcher" "$t/port/$APP"
    cp "$t/inst/usr/lib/$APP/$BIN_NAME" "$t/port/$BIN_NAME"
    got="$(env -u YTMD_USER_DATA -u XDG_CONFIG_HOME HOME="$t/home" "$t/port/$APP" portable)"
    want="|portable"
    [ "$got" = "$want" ] && ok "$label launcher resolves portable layout" || bad "$label launcher portable: got '$got' want '$want'"
}

validate_deps() {
    local deb="$1"
    local deps
    deps="$(dpkg-deb -f "$deb" Depends)"
    printf '  deps: %s\n' "$deps"
    local token
    for token in libwebkit2gtk-4.1-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
                 gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-pulseaudio gstreamer1.0-alsa; do
        case ", $deps" in
            *"$token"*) ok "Depends includes $token" ;;
            *) bad "Depends missing $token" ;;
        esac
    done
    case "$deps" in
        *"libgtk-3-0 | libgtk-3-0t64"*) ok "Depends includes libgtk-3-0 | libgtk-3-0t64" ;;
        *) bad "Depends missing libgtk-3-0 | libgtk-3-0t64" ;;
    esac
    if command -v apt-cache >/dev/null 2>&1 && apt-cache show bash >/dev/null 2>&1; then
        local part alt found
        IFS=',' read -ra parts <<< "$deps"
        for part in "${parts[@]}"; do
            part="$(printf '%s' "$part" | sed 's/^ *//;s/ *$//')"
            [ -n "$part" ] || continue
            found=0
            IFS='|' read -ra alts <<< "$part"
            for alt in "${alts[@]}"; do
                alt="$(printf '%s' "$alt" | sed 's/^ *//;s/ *$//;s/ (.*$//')"
                if apt-cache show "$alt" >/dev/null 2>&1; then found=1; break; fi
            done
            if [ "$found" = 1 ]; then ok "dependency resolvable in apt cache: $part"; else bad "dependency not found in apt cache: $part"; fi
        done
    else
        printf '  note  apt-cache has no package lists; dependency names asserted structurally only\n'
    fi
}

validate_control() {
    local deb="$1" f
    for f in Package Version Architecture Installed-Size Depends Maintainer Homepage Description Section; do
        if [ -n "$(dpkg-deb -f "$deb" "$f")" ]; then ok "control field $f"; else bad "control field $f missing"; fi
    done
    [ "$(dpkg-deb -f "$deb" Package)" = "$APP" ] && ok "Package=$APP" || bad "Package is $(dpkg-deb -f "$deb" Package)"
    [ "$(dpkg-deb -f "$deb" Version)" = "$VERSION" ] && ok "Version=$VERSION" || bad "Version mismatch"
    [ "$(dpkg-deb -f "$deb" Architecture)" = "$DEB_ARCH" ] && ok "Architecture=$DEB_ARCH" || bad "Architecture mismatch"
    [ "$(dpkg-deb -f "$deb" Section)" = "sound" ] && ok "Section=sound" || bad "Section is not sound"
    case "$(dpkg-deb -f "$deb" Installed-Size)" in
        ''|*[!0-9]*) bad "Installed-Size is not numeric" ;;
        *) ok "Installed-Size numeric" ;;
    esac
}

run_tests() {
    printf '\n== tests (extract into temporary prefixes, never install) ==\n'
    local tmp="$WORK/test"
    mkdir -p "$tmp"

    # --- .deb -------------------------------------------------------------
    printf '\n[deb]\n'
    local deb_prefix="$tmp/deb-prefix"
    if dpkg-deb -x "$DEB_OUT" "$deb_prefix"; then ok "dpkg-deb -x into temporary prefix"; else bad "dpkg-deb -x failed"; return; fi
    validate_control "$DEB_OUT"
    validate_deps "$DEB_OUT"
    expect_exec "$deb_prefix/usr/bin/$APP" "$deb_prefix"
    expect_exec "$deb_prefix/usr/lib/$APP/$BIN_NAME" "$deb_prefix"
    check "installed binary matches input sha256" [ "$(sha256sum "$deb_prefix/usr/lib/$APP/$BIN_NAME" | awk '{print $1}')" = "$BIN_SHA" ]
    expect_file "$deb_prefix/usr/share/applications/$APP.desktop" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/icons/hicolor/512x512/apps/$APP.png" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/metainfo/$APP.metainfo.xml" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/doc/$APP/copyright" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/doc/$APP/changelog.Debian.gz" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/doc/$APP/README.md" "$deb_prefix"
    expect_file "$deb_prefix/usr/share/doc/$APP/LICENSE" "$deb_prefix"
    local asset
    for asset in vyro.png vyro_white.png vyro_black.png tray.ico trayTemplate.png trayTemplate@2x.png \
                 controls/pause-button.png controls/play-button.png controls/play-next-button.png controls/play-previous-button.png; do
        expect_file "$deb_prefix/usr/share/$APP/assets/$asset" "$deb_prefix"
    done
    check "icon bytes match assets/icons/vyro.png" cmp -s "$deb_prefix/usr/share/icons/hicolor/512x512/apps/$APP.png" "$ASSETS/vyro.png"
    validate_desktop "$deb_prefix/usr/share/applications/$APP.desktop" \
        "$deb_prefix/usr/share/icons/hicolor/512x512/apps/$APP.png" "deb"
    validate_launcher "$deb_prefix/usr/bin/$APP" "deb"
    check "postinst syntax" sh -n "$LINUX/postinst"
    check "postrm syntax" sh -n "$LINUX/postrm"
    if grep -Eq 'xdg-mime[[:space:]]+default' "$LINUX/postinst"; then
        bad "postinst changes the default ytmd handler"
    else
        ok "postinst leaves the default ytmd handler unchanged"
    fi
    if grep -q 'youtube-music-desktop-app' "$LINUX/postinst"; then
        bad "postinst references the old app desktop file"
    else
        ok "postinst does not touch the old app handler"
    fi
    # Collision checks against the installed old Electron app.
    local list="$tmp/deb-list"
    dpkg-deb --contents "$DEB_OUT" > "$list"
    if grep -q 'usr/bin/youtube-music-desktop-app$' "$list"; then bad "deb installs /usr/bin/youtube-music-desktop-app (collides with the old app)"; else ok "no /usr/bin/youtube-music-desktop-app in deb"; fi
    if grep -q 'youtube-music-desktop-app\.desktop' "$list"; then bad "deb installs a youtube-music-desktop-app desktop file"; else ok "no old-app desktop file name in deb"; fi
    if grep -q 'hicolor/.*/ytmd\.png' "$list"; then bad "deb installs hicolor icon vyro.png (collides)"; else ok "no hicolor vyro.png collision"; fi
    if grep -q "usr/bin/$APP$" "$list"; then ok "deb installs usr/bin/$APP"; else bad "deb missing usr/bin/$APP"; fi
    # Executing the binary only when the host matches the package architecture.
    if [ "$HOST_ARCH" = "$APPIMAGE_ARCH" ] || { [ "$HOST_ARCH" = "arm64" ] && [ "$APPIMAGE_ARCH" = "aarch64" ]; }; then
        local out
        out="$(env -u YTMD_USER_DATA -u XDG_CONFIG_HOME HOME="$tmp/home" XDG_CONFIG_HOME="$tmp/xdg" "$deb_prefix/usr/bin/$APP" --version 2>&1 || true)"
        case "$out" in
            "vyro "*) ok "extracted deb launcher --version: $out" ;;
            *) bad "extracted deb launcher --version output: $out" ;;
        esac
        out="$(env -u YTMD_USER_DATA HOME="$tmp/home" XDG_CONFIG_HOME="$tmp/xdg" "$deb_prefix/usr/bin/$APP" --print-config-path 2>&1 || true)"
        [ "$out" = "$tmp/xdg/$APP/config.json" ] && ok "extracted deb launcher --print-config-path isolated: $out" || bad "extracted deb --print-config-path: $out"
    else
        printf '  note  host arch %s != package arch %s; skipping execution of the extracted x86/arm binary (package validated by extraction/contents; run on a matching host for --version)\n' "$HOST_ARCH" "$APPIMAGE_ARCH"
    fi

    # --- portable archive -------------------------------------------------
    printf '\n[portable archive]\n'
    local plist="$tmp/portable-list"
    tar -tzf "$PORTABLE_OUT" > "$plist"
    if grep -Eq '^/|(^|/)\.\.(/|$)' "$plist"; then bad "portable archive has absolute or .. paths"; else ok "portable archive paths are relative and traversal-free"; fi
    local pp="$tmp/portable-prefix"
    mkdir -p "$pp"
    if tar -xzf "$PORTABLE_OUT" -C "$pp"; then ok "tar -xzf into temporary prefix"; else bad "portable archive extraction failed"; fi
    expect_exec "$pp/$APP/$APP" "$pp/$APP"
    expect_exec "$pp/$APP/$BIN_NAME" "$pp/$APP"
    check "portable binary matches input sha256" [ "$(sha256sum "$pp/$APP/$BIN_NAME" | awk '{print $1}')" = "$BIN_SHA" ]
    expect_file "$pp/$APP/share/applications/$APP.desktop" "$pp/$APP"
    expect_file "$pp/$APP/share/icons/hicolor/512x512/apps/$APP.png" "$pp/$APP"
    expect_file "$pp/$APP/share/metainfo/$APP.metainfo.xml" "$pp/$APP"
    expect_file "$pp/$APP/share/$APP/assets/tray.ico" "$pp/$APP"
    expect_file "$pp/$APP/LICENSE" "$pp/$APP"
    validate_desktop "$pp/$APP/share/applications/$APP.desktop" \
        "$pp/$APP/share/icons/hicolor/512x512/apps/$APP.png" "portable"
    validate_launcher "$pp/$APP/$APP" "portable"
    if grep -Eq '(^|/)youtube-music-desktop-app$|youtube-music-desktop-app\.desktop' "$plist"; then
        bad "portable archive has an old-app-colliding name"
    else
        ok "portable archive has no old-app-colliding names"
    fi

    # --- RPM --------------------------------------------------------------
    printf '\n[rpm]\n'
    local rpm_prefix="$tmp/rpm-prefix"
    if python3 "$ROOT/scripts/rpm-verify.py" "$RPM_OUT" --extract "$rpm_prefix" \
            --expect "name=$APP" --expect "version=$VERSION" --expect "arch=$RPM_ARCH" \
            --expect "license=GPL-3.0-only" --expect "payloadformat=cpio" \
            --expect "payloadcompressor=gzip"; then
        ok "rpm structure/signature/payload verify and extract"
    else
        bad "rpm verification failed"
    fi
    expect_exec "$rpm_prefix/usr/bin/$APP" "$rpm_prefix"
    expect_exec "$rpm_prefix/usr/lib/$APP/$BIN_NAME" "$rpm_prefix"
    check "rpm binary matches input sha256" [ "$(sha256sum "$rpm_prefix/usr/lib/$APP/$BIN_NAME" | awk '{print $1}')" = "$BIN_SHA" ]
    expect_file "$rpm_prefix/usr/share/applications/$APP.desktop" "$rpm_prefix"
    expect_file "$rpm_prefix/usr/share/icons/hicolor/512x512/apps/$APP.png" "$rpm_prefix"
    expect_file "$rpm_prefix/usr/share/metainfo/$APP.metainfo.xml" "$rpm_prefix"
    for asset in vyro.png vyro_white.png vyro_black.png tray.ico trayTemplate.png trayTemplate@2x.png \
                 controls/pause-button.png controls/play-button.png controls/play-next-button.png controls/play-previous-button.png; do
        expect_file "$rpm_prefix/usr/share/$APP/assets/$asset" "$rpm_prefix"
    done
    validate_desktop "$rpm_prefix/usr/share/applications/$APP.desktop" \
        "$rpm_prefix/usr/share/icons/hicolor/512x512/apps/$APP.png" "rpm"
    validate_launcher "$rpm_prefix/usr/bin/$APP" "rpm"

    # --- AppImage ---------------------------------------------------------
    printf '\n[appimage]\n'
    if [ "$APPIMAGE_STATUS" = "built" ] && [ -f "$APPIMAGE_OUT" ]; then
        case "$(file -b "$APPIMAGE_OUT")" in
            *ELF*"$BIN_ARCH_TOKEN"*) ok "AppImage is an ELF for $APPIMAGE_ARCH" ;;
            *) bad "AppImage is not an ELF for $APPIMAGE_ARCH: $(file -b "$APPIMAGE_OUT")" ;;
        esac
        [ -x "$APPIMAGE_OUT" ] && ok "AppImage is executable" || bad "AppImage is not executable"
        local off ai_prefix="$tmp/appimage-prefix" extracted=0
        if command -v unsquashfs >/dev/null 2>&1; then
            # The squashfs superblock starts at one of the "hsqs" magic offsets in
            # the runtime+payload file; try them from the end backwards.
            for off in $(grep -abo 'hsqs' "$APPIMAGE_OUT" | cut -d: -f1 | tac); do
                rm -rf "$ai_prefix"
                if unsquashfs -o "$off" -d "$ai_prefix" "$APPIMAGE_OUT" >/dev/null 2>&1; then
                    extracted=1
                    ok "AppImage squashfs payload extracted at offset $off into temporary prefix"
                    break
                fi
            done
        fi
        if [ "$extracted" = 1 ]; then
            expect_exec "$ai_prefix/AppRun" "$ai_prefix"
            expect_file "$ai_prefix/$APP.desktop" "$ai_prefix"
            expect_file "$ai_prefix/$APP.png" "$ai_prefix"
            expect_exec "$ai_prefix/usr/bin/$APP" "$ai_prefix"
            check "AppImage binary matches input sha256" [ "$(sha256sum "$ai_prefix/usr/lib/$APP/$BIN_NAME" | awk '{print $1}')" = "$BIN_SHA" ]
            validate_desktop "$ai_prefix/$APP.desktop" "$ai_prefix/$APP.png" "appimage"
            validate_launcher "$ai_prefix/usr/bin/$APP" "appimage"
        else
            bad "could not extract AppImage squashfs payload (unsquashfs unavailable or no valid offset)"
        fi
    else
        printf '  note  AppImage not built: %s\n' "$APPIMAGE_STATUS"
    fi

    printf '\n== test summary: %d passed, %d failed ==\n' "$PASS_COUNT" "$FAIL_COUNT"
}

# ---------------------------------------------------------------------------
# Size report
# ---------------------------------------------------------------------------
write_report() {
    local deb_bytes portable_bytes portable_kib deb_kib deb_extracted_kib
    deb_bytes="$(stat -c %s "$DEB_OUT")"
    portable_bytes="$(stat -c %s "$PORTABLE_OUT")"
    deb_kib="$(dpkg-deb -f "$DEB_OUT" Installed-Size)"
    deb_extracted_kib="$(du -sk "$WORK/test/deb-prefix" | awk '{print $1}')"
    portable_kib="$(du -sk "$WORK/test/portable-prefix/$APP" | awk '{print $1}')"
    local mb_deb kib_deb mib_deb
    mb_deb="$(awk -v b="$deb_bytes" 'BEGIN{printf "%.2f", b/1000000}')"
    kib_deb="$(awk -v k="$deb_kib" 'BEGIN{printf "%.0f", k}')"
    mib_deb="$(awk -v k="$deb_kib" 'BEGIN{printf "%.2f", k/1024}')"
    local port_mb port_mib
    port_mb="$(awk -v b="$portable_bytes" 'BEGIN{printf "%.2f", b/1000000}')"
    port_mib="$(awk -v k="$portable_kib" 'BEGIN{printf "%.2f", k/1024}')"
    local ai_mb="—" ai_mib="—"
    if [ "$APPIMAGE_BYTES" != "0" ]; then
        ai_mb="$(awk -v b="$APPIMAGE_BYTES" 'BEGIN{printf "%.2f", b/1000000}') MB"
        ai_mib="$(awk -v b="$APPIMAGE_BYTES" 'BEGIN{printf "%.2f", b/1048576}') MiB"
    fi
    mkdir -p "$(dirname "$REPORT")"
    cat > "$REPORT" <<EOF
# Size report — \`vyro\` ${VERSION} (${DEB_ARCH})

Generated by \`scripts/package.sh\` from the current \`ytm-app\` binary
(\`vyro\`, ${BIN_BYTES} bytes, sha256 \`${BIN_SHA}\`).

> **Note:** these numbers measure the packaging overhead and artifact shape for
> the binary passed with \`--binary\`.

## Packages produced

| Artifact | File size | Installed / extracted size |
| --- | ---: | ---: |
| \`.deb\` (\`${APP}_${VERSION}_${DEB_ARCH}.deb\`) | ${mb_deb} MB | ${kib_deb} KiB = ${mib_deb} MiB (\`Installed-Size\`; extracted ${deb_extracted_kib} KiB) |
| \`.rpm\` (\`${APP}-${VERSION}-1.${RPM_ARCH}.rpm\`) | ${RPM_BYTES} bytes | — (validated by rpm-verify.py extraction) |
| Portable archive (\`${PORTABLE_NAME}\`) | ${port_mb} MB (${portable_bytes} bytes) | ${port_mib} MiB extracted |
| AppImage (\`$(basename "$APPIMAGE_OUT")\`) | ${ai_mb} | ${ai_mib} |
| Single binary (\`${BIN_NAME}\`) | ${BIN_BYTES} bytes ($(awk -v b="$BIN_BYTES" 'BEGIN{printf "%.2f", b/1048576}') MiB) | — |

AppImage status: **${APPIMAGE_STATUS}**${APPIMAGE_NOTE:+ — ${APPIMAGE_NOTE}}.

## What is in the .deb

* launcher \`/usr/bin/${APP}\` + binary \`/usr/lib/${APP}/${BIN_NAME}\`
* desktop entry with \`MimeType=x-scheme-handler/ytmd;\` and icons from
  \`assets/icons/\` (\`vyro.png\` 512×512 → hicolor; tray/control PNGs under
  \`/usr/share/${APP}/assets/\`)
* AppStream metadata, DEP-5 copyright, Debian changelog, README, LICENSE
* runtime dependencies: WebKitGTK 4.1 (\`libwebkit2gtk-4.1-0\`), GTK 3,
  \`gstreamer1.0-plugins-{base,good,bad}\`, \`gstreamer1.0-libav\`,
  \`gstreamer1.0-pulseaudio\`, \`gstreamer1.0-alsa\` (see \`packaging/README.md\`
  for what breaks when each is missing)

## Tests

$(if [ "$FAILED" = 0 ]; then echo "All ${PASS_COUNT} package validation checks passed (deb, rpm, portable archive, AppImage extraction; desktop entry, dependency list, archive contents, launcher/config isolation, collision checks)."; else echo "**${FAIL_COUNT} checks failed** (see script output)."; fi)
EOF
    note "wrote $REPORT"
}

build_deb
build_portable
build_rpm
build_appimage
run_tests
write_report

if [ "$FAILED" != 0 ]; then
    printf 'package.sh: %d validation check(s) failed\n' "$FAIL_COUNT" >&2
    exit 1
fi
note "ok — packages in $OUT"
