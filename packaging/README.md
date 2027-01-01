# Packaging — VYRO

This directory holds the native packaging for the `ytm-app` binary (cargo
binary `vyro`). Linux (`.deb`, rootless `.rpm`, portable `.tar.gz`, AppImage)
is built and tested by `scripts/package.sh`; the Windows and macOS
configurations are **UNTESTED** (Linux was the only platform available).
`packaging/publisher.json` holds the publisher metadata and
`scripts/publish-local.py` assembles a local release directory (F402);
`scripts/build-matrix.sh` is the local-only matrix equivalent of F408, and
`scripts/build-rpm.py`/`scripts/rpm-verify.py` build and validate the `.rpm`
without root or `rpmbuild` (F401). There are no `.github` workflows.

## Naming

VYRO uses its own identity everywhere; it never shares files with the old Electron
app (`youtube-music-desktop-app`) or with the earlier build of this app
(`ytmdesktop-rs`, the previous name):

| Item | Value |
| --- | --- |
| Debian package | `vyro` |
| Executable in PATH | `/usr/bin/vyro` (launcher) |
| Real binary | `/usr/lib/vyro/vyro.bin` |
| Desktop file | `vyro.desktop` |
| Icon (hicolor) | `vyro.png` |
| AppStream id | `app.vyro.desktop` |
| Config directory | `~/.config/vyro` (the binary's own default; `YTMD_USER_DATA` overrides it) |
| Single-instance socket | `vyro.sock` |
| MPRIS name | `org.mpris.MediaPlayer2.vyro` |
| Protocol | `x-scheme-handler/ytmd` declared, never made default by the package; the user can register it in the app |

The cargo binary is built as `vyro` and installed as `vyro.bin` behind a
`/usr/bin/vyro` launcher. The launcher only locates and executes the binary: it
finds `vyro.bin` next to itself (portable archive, AppImage) or in
`../lib/vyro/vyro.bin` (deb install) and execs it. It does **not** set
`YTMD_USER_DATA`; the app picks its own `~/.config/vyro` data folder. An
explicit `YTMD_USER_DATA` in the environment still overrides it.

Icons come from the repo's `assets/icons/` (`vyro.png` 512×512,
`vyro.ico`, the tray icons and the four
`controls/*-button.png` files). The assets are installed under
`/usr/share/vyro/assets/` (and in the hicolor theme for the app icon).

## Linux packages

`scripts/package.sh` builds from a given `ytm-app` binary:

```bash
# default: target/release/vyro, output under dist/
scripts/package.sh --binary /path/to/vyro --out dist
```

It produces, and then **tests by extracting into a temporary prefix (never
installing on the system)**:

* `vyro_<version>_<arch>.deb`
* `vyro-<version>-1.<rpm-arch>.rpm` — written directly by
  `scripts/build-rpm.py` (RPM v3 lead/signature/header + gzip cpio payload) with
  no root and no `rpmbuild`, then parsed, signature-checked and extracted by
  `scripts/rpm-verify.py`. The build box has no `rpm`/`rpmbuild` CLI, so the RPM
  is structurally validated rather than opened with the distro `rpm` tool; see
  F401/F410.
* `vyro-<version>-linux-<arch>.tar.gz` (portable archive; extract anywhere and
  run `vyro/vyro`)
* `vyro-<version>-<arch>.AppImage` — built when `appimagetool` works without
  root. The script uses an existing `appimagetool` on `PATH` or downloads the
  continuous `appimagetool` release into
  `${XDG_CACHE_HOME:-~/.cache}/vyro-packaging`, extracts it with
  `--appimage-extract` (no FUSE/root needed), and uses the
  `AppImage/type2-runtime` runtime for the target architecture. If the download
  or tooling fails, the AppImage step is skipped with a clear message and the
  report says so.
* `packaging/SIZE-REPORT.md` — generated size report (not tracked).

### Linux runtime dependencies (legacy package metadata)

The Linux package metadata still declares the libraries below from the earlier
web-player build:

```
libwebkit2gtk-4.1-0, libgtk-3-0 | libgtk-3-0t64,
gstreamer1.0-plugins-base, gstreamer1.0-plugins-good,
gstreamer1.0-plugins-bad, gstreamer1.0-libav,
gstreamer1.0-pulseaudio, gstreamer1.0-alsa
```

`Recommends: xdg-utils` (external-link opening via `xdg-open`). The current app
has its own native player (pure Rust decode) and no web player; the Windows
build does not use these libraries at all (only WebView2 for sign-in). The old
per-library failure descriptions are historical.

### `.deb` contents

```
/usr/bin/vyro                         launcher (execs the binary; sets no data folder)
/usr/lib/vyro/vyro.bin               the cargo binary (renamed)
/usr/share/applications/vyro.desktop  launcher + x-scheme-handler/ytmd
/usr/share/icons/hicolor/512x512/apps/vyro.png
/usr/share/metainfo/vyro.metainfo.xml
/usr/share/vyro/assets/...            tray/window/control icons from assets/icons
/usr/share/doc/vyro/{copyright,changelog.Debian.gz,README.md,LICENSE}
```

`DEBIAN/postinst` refreshes the desktop database only. It declares
`x-scheme-handler/ytmd` support but does **not** change the default `ytmd://`
handler, so another app's association is kept until the user asks VYRO to take
over. `postrm` refreshes the desktop database. Nothing in the tests runs these
scripts.

## Linux build requirements (F409)

The development packages needed to build the workspace are listed in
`packaging/linux/build-requirements.txt` (Debian/Ubuntu) and
`packaging/linux/build-requirements-rpm.txt` (Fedora/RHEL), with the rationale in
`docs/BUILDING.md`. Install them with your package manager; the build and
packaging scripts themselves never require root.

## Publisher and local release bundle (F402)

`packaging/publisher.json` names the product/publisher, feed contract and
artifact patterns. `scripts/publish-local.py` copies built artifacts into an
output directory, writes `SHA256SUMS` and `release.json`, and (given an Ed25519
private key and feed base URL) writes a signed `update-manifest.json` in the
`vyro-update-v1` format. It is local-only: no network, no upload and no
workflow is added. Serve the output directory directly at the manifest's base URL
without HTTP redirects (the updater refuses redirects; GitHub release asset URLs
normally redirect to another host and would need an explicit allowlist).

## Local build matrix (F408)

`scripts/build-matrix.sh --dry-run` prints the six rows (linux/windows/macos ×
x64/arm64) with fmt, clippy, test and package steps. Running it without
`--dry-run` executes the checks for the current host with local cargo. There are
no `.github` workflows.

## Windows — primary shipped target (cross-built and packaged on Linux)

`packaging/windows/vyro.nsi` (NSIS 3) builds a **per-user** installer with no
admin rights (`RequestExecutionLevel user`, install under
`%LOCALAPPDATA%\Programs\VYRO`) and is built on a Linux build host without root
by `scripts/windows-package.py`; the same script builds the portable ZIP
(`vyro-<version>-windows-x64-portable.zip`, folder `VYRO`) and the installer
(`vyro-<version>-windows-x64-setup.exe`). The build uses the pinned llvm-mingw
toolchain (see `docs/BUILDING.md`).
`scripts/windows-package.py` stages `vyro.exe`, the bundled
`WebView2Loader.dll` (x64, used only by the sign-in page), its Microsoft WebView2
redistribution licence/notice (`WEBVIEW2-LICENSE.txt`, `WEBVIEW2-NOTICE.txt`),
`vyro.ico`, `assets/` from `assets/icons/`, `README.md` (this file),
`WINDOWS-README.txt`, `README-FIRST-TRY.txt` (from `PORTABLE-README.txt`),
`LICENSE`, `THIRD-PARTY-NOTICES.txt` and `BUILD-INFO.txt`.

* **Replacing the earlier build:** the installer closes the old app (or asks you
  to quit it first), removes its program files and shortcuts, moves the
  start-at-sign-in entry and the `ytmd://` registration, and keeps the old data.
  The old Electron app and its `%APPDATA%\YouTube Music Desktop App` folder are
  never touched.
* **First start:** VYRO copies settings, history, recommendations, resume state,
  cache and sign-in from the previous app's `%APPDATA%\Magpi` folder (and the older
  `%APPDATA%\ytmdesktop-rs`) to `%APPDATA%\VYRO`, checks the copy, and keeps the
  old folders as backups. If the copy fails, the old data is untouched and it retries
  on the next start.
* **App data and identity:** data is under `%APPDATA%\VYRO`, cache under
  `%LOCALAPPDATA%\VYRO\cache`, and the log is `%APPDATA%\VYRO\logs\main.log`.
  The AppUserModelID is `VYRO.Desktop`, the Start Menu entry is `VYRO`, and the
  uninstall key is `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\vyro`.
* **WebView2 Runtime:** not installed or required by the installer. Only sign-in uses
  it; without it the app says so and links Microsoft's download page. No other runtime
  is required (no VC++ redistributable, no llvm-mingw runtime DLLs; the x64
  `WebView2Loader.dll` is bundled with its licence/notice and loaded only for sign-in).
* **ytmd:// only on request:** the optional NSIS component
  "Register ytmd:// protocol handler (optional)" is unchecked by default; leave it
  off to keep another app's handler.
* **Clean uninstall:** removes shortcuts, installed files, HKCU uninstall/identity
  keys, its own Run value (only if it still points at this install) and
  `HKCU\Software\Classes\ytmd` only when its command still points at this install
  (restoring a previously remembered handler). It asks before deleting the
  `%APPDATA%\VYRO` and `%LOCALAPPDATA%\VYRO` data/cache dirs, with **No** as the
  default. It deletes only an explicit list of installed files and never
  recursively deletes the chosen install folder. WebView2 Runtime is shared and
  left alone. The old `%APPDATA%\Magpi` and `%APPDATA%\ytmdesktop-rs` folders are
  left alone.
* **Unsigned:** builds are not Authenticode-signed, so Windows SmartScreen may show
  "Windows protected your PC" on first run and antivirus tools may warn about a new
  unsigned file. If you got the build you expected, choose "More info" → "Run anyway";
  if you are unsure where it came from, stop and get a fresh copy instead of turning
  off security protection. See `packaging/windows/WINDOWS-README.txt`.

### Native audio build

There is one Windows build: the native audio engine (`ytm-native-audio`) is always
included, and the app has no web player or Classic view. WebView2 is used only for
the sign-in page. `scripts/windows-package.py` has no variant option; it builds
and stages the same package for the installer and portable zip. Staged file
mtimes are normalized before NSIS so installers are deterministic; the executable
is built with `--no-insert-timestamp`. The package carries `README-FIRST-TRY.txt`
(from `PORTABLE-README.txt`), `WINDOWS-README.txt` and this file as `README.md`.
Using the app's own player is against YouTube's terms. It stops on a bot check, verification request or account warning.

`scripts/windows-inspect.py <exe>` verifies the PE32+ x86-64 GUI subsystem, no console,
imports (including bundled `WebView2Loader.dll`, no VC++/llvm-mingw runtime DLLs),
icon/group icon, VERSIONINFO fields, and the PerMonitorV2/longPathAware/asInvoker
manifest. `scripts/tests/windows_package_test.py` walks the complete PE import closure
of the exe and every bundled DLL, checks the x64 `WebView2Loader.dll` hash/architecture
and licence files, and fails if any imported non-system DLL is absent (including from
both the zip and the 7z-extracted installer). The legacy Inno Setup `.iss` script
was deleted; `packaging/windows/vyro.nsi` is the only installer script.

## macOS — legacy/not shipped (Windows-only target)

* `packaging/macos/Info.plist`: bundle id `app.vyro.desktop`,
  `CFBundleExecutable=vyro`, `CFBundleIconFile=vyro.icns`,
  `LSApplicationCategoryType=public.app-category.music`, and `CFBundleURLTypes`
  registering the `ytmd` scheme.
* `packaging/macos/vyro.launcher`: execs `vyro.bin` next to itself; it sets no
  data folder.
* `packaging/macos/build-app-bundle.sh`: assembles `vyro.app` and
  `vyro-<version>-macos.zip`. WKWebView is part of macOS 11+, so there is no
  WebView2-style runtime dependency.

Not run on macOS (the script only uses POSIX tools and is marked untested).

## Tests run by `scripts/package.sh`

* `.deb` is extracted with `dpkg-deb -x` into a temporary prefix (never
  installed) and its file list, ownership-independent modes, SHA-256 of the
  binary, desktop entry (required keys, `Exec=vyro %U`,
  `MimeType=x-scheme-handler/ytmd;`, icon file exists), and absence of
  old-app-colliding names (`/usr/bin/youtube-music-desktop-app`,
  `youtube-music-desktop-app.desktop`) are checked.
* The `.rpm` is checked by `scripts/rpm-verify.py`: lead/header magic, signed
  size/MD5/SHA-1/SHA-256 over header+payload, payload SHA-256, gzip cpio
  extraction, header/payload path and file digest agreement, plus the same
  desktop/launcher/binary/assets checks as the `.deb`.
* `dpkg-deb -f` control fields and the full dependency list are asserted; every
  dependency alternative is resolved against `apt-cache` when available.
* The launcher is syntax-checked (`sh -n`) and exercised with a fake binary to
  prove it resolves both installed and portable layouts and leaves the data
  folder to the app: it does not set `YTMD_USER_DATA`, it passes through an
  explicit `YTMD_USER_DATA`, and it does not touch the old Electron config path.
* The portable archive is listed for path traversal/absolute names, extracted
  to a temporary prefix, and the same file/desktop/launcher/SHA checks run.
* The AppImage (when built) is checked as an ELF for the target architecture
  and its squashfs payload is extracted with `unsquashfs -o <offset>` into a
  temporary prefix to assert the same files.
* If the host architecture matches the package, the extracted launcher is run
  (`--version`, `--print-config-path`) with a temporary `HOME`; on a
  cross-architecture host this step is reported as skipped (the package can be
  run on a matching host).
