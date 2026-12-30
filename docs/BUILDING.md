# Building VYRO

The Rust workspace lives at the repository root (`Cargo.toml`) and builds the
`vyro` binary from `crates/ytm-app` (the package/launcher identity is `vyro`;
see `docs/DECISIONS.md` D-041). The app has its own native audio engine and
egui interface; on Windows only the sign-in page uses WebView2.

The workspace requires **Rust 1.88+ (edition 2024)** and Cargo. It uses
`rustls` with the `ring` provider, so a C compiler is needed; there is no OpenSSL
or cmake/nasm requirement on Windows/macOS (that is why `ring` is used explicitly).

## Requirements per OS

### Linux

The exact Linux build dependencies are kept in
`packaging/linux/build-requirements.txt` (Debian/Ubuntu) and
`packaging/linux/build-requirements-rpm.txt` (Fedora/RHEL) (F409). Install them on
your build machine (root is only needed for your own package manager; the build
scripts themselves never use root):

```bash
# Debian/Ubuntu 24.04+ / Debian 12+
sudo apt-get install $(grep -v '^#' packaging/linux/build-requirements.txt)
# Fedora/RHEL
sudo dnf install $(grep -v '^#' packaging/linux/build-requirements-rpm.txt)
```

They cover:

* a C compiler and `pkg-config` (for `ring` and the QuickJS C sources)
* X11/Wayland and OpenGL/EGL development headers for `winit`/`eframe`
  (`libx11-dev`, `libxcb1-dev`, `libxrandr-dev`, `libxi-dev`, `libxcursor-dev`,
  `libxinerama-dev`, `libwayland-dev`, `libxkbcommon-dev`, `libgl1-mesa-dev`,
  `libegl1-mesa-dev`)
* `libdbus-1-dev` / `dbus-devel` for the D-Bus session used at runtime by MPRIS,
  notifications and single-instance
* the GTK 3, WebKitGTK 4.1 and GStreamer development packages (`libgtk-3-dev`,
  `libwebkit2gtk-4.1-dev`, `libgstreamer1.0-dev`,
  `libgstreamer-plugins-base1.0-dev`) kept for the legacy package metadata and
  the sign-in tooling (the native app itself plays audio in pure Rust)

There are no `.github` workflows; the local-only equivalent is
`scripts/build-matrix.sh` (F408).

### Windows (cross-built on Linux with llvm-mingw)

The Windows release `.exe` cross-builds on Linux without sudo and without
accepting any Microsoft SDK licence, using the pinned, checksum-verified
llvm-mingw toolchain `llvm-mingw-20261215-ucrt-ubuntu-22.04-x86_64` (sha256
`7f4e94c4c3a22644d55d161c15c3c0cb4aae2373a83af87e460bb8c0af7058be`). It provides
`x86_64-w64-mingw32-clang` for `ring`, the linker, and `windres` for the
icon/version/manifest resources. No Visual Studio, MSVC SDK, Wine or Windows
machine is needed to build; runtime checks still need Windows.

Build command (from this checkout):

```bash
export PATH="$HOME/.local/opt/ytm-toolchains/llvm-mingw-20261215-ucrt-ubuntu-22.04-x86_64/bin:$PATH"
export CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-clang
export CXX_x86_64_pc_windows_gnu=x86_64-w64-mingw32-clang++
export AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-clang
cargo build --release --target x86_64-pc-windows-gnu -p ytm-app
```

The exe lands at
`target/x86_64-pc-windows-gnu/release/vyro.exe`.
It is PE32+ x86-64, Windows GUI subsystem (no console), and embeds `vyro.ico`, a
`VERSIONINFO` resource, and an asInvoker/PerMonitorV2/longPathAware manifest.

Inspect and package it (NSIS 3 and Python are user-local; no root):

```bash
python3 scripts/windows-inspect.py <exe>

# one-time user-local NSIS 3.10 (no root):
mkdir -p ~/toolchains/nsis-debs ~/toolchains/nsis-root
(cd ~/toolchains/nsis-debs && apt-get download nsis nsis-common)
for f in ~/toolchains/nsis-debs/*.deb; do
  dpkg-deb -x "$f" ~/toolchains/nsis-root
done

python3 scripts/windows-package.py \
  --loader "$(find ~/.cargo/registry/src -path '*webview2-com-sys-*/x64/WebView2Loader.dll' | head -1)" \
  --out <out-dir> --version 0.8.0 \
  --makensis ~/toolchains/nsis-root/usr/bin/makensis \
  --nsis-root ~/toolchains/nsis-root
```

This produces `vyro-<ver>-windows-x64-portable.zip` (folder `VYRO`) and
`vyro-<ver>-windows-x64-setup.exe`. The exe imports `WebView2Loader.dll`
(the standard dynamic WebView2 loader for the GNU ABI; it is shipped next to the exe in
both artifacts, with `WEBVIEW2-LICENSE.txt` and `WEBVIEW2-NOTICE.txt` from the
Microsoft.Web.WebView2 package) and no VC++/llvm-mingw runtime DLLs (`libunwind`,
`libc++`, `libgcc`, `libstdc++`, `libwinpthread` are not imported; checked from the PE
import tables). `webview2-com-sys` 0.39.1 hard-codes
`link(name = "WebView2LoaderStatic", kind = "static")` only for `target_env = "msvc"`;
for `x86_64-pc-windows-gnu` it only supports the dynamic import library, so the x64 DLL
remains a required adjacent file. The DLL itself imports only Windows system DLLs
(`KERNEL32.dll`, delay `ADVAPI32.dll`/`ole32.dll`). Windows 10/11 UCRT is a system
component. `scripts/windows-inspect.py` fails on any unexpected non-system import, and
`scripts/tests/windows_package_test.py` recursively walks the exe + bundled DLL import
closure and explicitly fails when a non-system import (for example
`WebView2Loader.dll`) is missing from the zip or installer.
Microsoft Edge WebView2 Runtime (Evergreen) is needed only for signing in; the installer
neither installs nor requires it. The NSIS installer is per-user
(`%LOCALAPPDATA%\Programs\VYRO`, no admin), replaces the earlier build of this app
(closes it or asks you to quit it first, removes its program files and shortcuts, moves
the start-at-sign-in entry and `ytmd://` registration, keeps the old data), registers
`ytmd://` only when the optional component is selected (off by default, so another
app's handler is kept), and uninstalls its files, shortcuts, HKCU keys, optional
`ytmd://` key (only when it still points at this install), Run value and (after asking)
the `VYRO` config/cache directories; a previous ytmd:// handler is restored when the
user opted into the optional registration. The old `%APPDATA%\Magpi` folder (previous
app, Magpi 0.7.x) and `%APPDATA%\ytmdesktop-rs` folder are kept. On first start VYRO
copies settings, history, recommendations, resume state, cache and sign-in from them to
`%APPDATA%\VYRO`, checks the copy, keeps the old folders as backups, and retries on the
next start if the copy fails. The portable zip never registers ytmd:// implicitly:
`vyro.exe --register-protocol` opts in (`--force-protocol` explicitly replaces another
app's handler, otherwise it refuses), and `--unregister-protocol` removes only our own
entry. Unsigned builds trigger SmartScreen; documented in
`packaging/windows/WINDOWS-README.txt`.

The Windows resource build (`crates/ytm-app/build.rs` + `packaging/windows/vyro.manifest`)
needs `windres` from the toolchain. Do not point Cargo at MSVC or the old Electron app's
update feed; `WebView2Loader.dll` must stay next to the exe in the installer/zip.
Windows runtime behaviour is compile-checked only on a Linux build host — no row
requiring a real Windows run is `done` yet.

### macOS

* Xcode command-line tools (clang, linker, `codesign` if you sign)
* Rust toolchain; WKWebView is part of macOS 11+
* `packaging/macos/build-app-bundle.sh` and `Info.plist` assemble the `.app`/ZIP

No macOS machine was available: the macOS `ytm-os` backends and bundle script are
**compile-checked only / untested**.

## Build and run

```bash
# Debug build/run of the main binary
cargo run -p ytm-app
cargo run -p ytm-app -- --demo          # offline demo API/player, no network
cargo run -p ytm-app -- --hidden        # tray-only start
cargo run -p ytm-app -- --version
cargo run -p ytm-app -- --check
cargo run -p ytm-app -- --register-protocol   # opt in to ytmd:// (refuses foreign handler)
cargo run -p ytm-app -- --unregister-protocol # remove only our own handler

# Release build
cargo build --release -p ytm-app
# binary: target/release/vyro
```

The native player runs inside the app; helper work (such as the player-script
solver) runs as a short-lived copy of the same `vyro` executable. There is no
separate installed player binary.

### Packaging

Linux (`.deb`, rootless `.rpm`, portable `.tar.gz`, AppImage when `appimagetool`
is available):

```bash
scripts/package.sh --binary target/release/vyro --out dist
```

The script extracts and validates the packages in a temporary prefix (never
installs them) and writes a generated `packaging/SIZE-REPORT.md` (not tracked). The `.rpm` is built by
`scripts/build-rpm.py` without root or `rpmbuild`, and validated/extracted by
`scripts/rpm-verify.py` (F401). `appimagetool` is taken from `PATH` or downloaded
into the cache; offline without a cached tool the AppImage step is skipped with a
message.

Local release publisher (F402, no hosted workflow, never uploads): assemble the
already-built artifacts and a signed update manifest locally with:

```bash
scripts/publish-local.py --artifacts dist --out release --version 0.8.0 \
  --commit "$(git rev-parse HEAD)" --branch "$(git branch --show-current)" \
  --build-date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --key update-key.pem --base-url https://updates.example.test/ytmd
```

Publisher metadata lives in `packaging/publisher.json`. Serve the output
directory directly at `--base-url`: the signed-feed updater still refuses HTTP
redirects, so the manifest, archive and changelog must be reachable at those
URLs without redirecting to another host.

For the built-in public GitHub Releases source (`uintptr64/VYRO`), build the
Windows artifacts and publish them with the release helper (it uploads the setup
exe, portable zip, `SHA256SUMS` and optional signed `update-manifest.json` via
`gh release create`):

```bash
scripts/github-release.py --artifacts dist --version 0.8.0 \
  --notes "VYRO 0.8.0" --key update-key.pem
```

The app needs no GitHub token or setup to update from the public repository
(download, verify, stage, install and restart happen automatically); `gh` still
uses its own login to publish. See `docs/RELEASING.md` for the optional Ed25519
key setup. The local build matrix equivalent to F408 is
`scripts/build-matrix.sh --dry-run` (or without `--dry-run` to run
fmt/clippy/tests/package for the current host locally).

Windows: build the release `.exe` with the llvm-mingw command above, then
`scripts/windows-inspect.py` and `scripts/windows-package.py` produce the portable ZIP
(`vyro-<ver>-windows-x64-portable.zip`, folder `VYRO`) and the NSIS per-user
installer (`vyro-<ver>-windows-x64-setup.exe`, `packaging/windows/vyro.nsi`; see the
Windows section).

### Third-party notices and final Windows build parameters

The committed `packaging/windows/THIRD-PARTY-NOTICES.txt` is generated from the source
worktree's `Cargo.lock` (including the Windows dependency graph and native-audio crates).
**After any Cargo.lock/Cargo.toml change, regenerate it before packaging:**

```bash
python3 scripts/generate-third-party-notices.py --source-dir . \
  --out packaging/windows/THIRD-PARTY-NOTICES.txt
python3 scripts/tests/windows_package_test.py
```

The test fails if `Cargo.lock` and the notices disagree, if licence texts are altered, or
if the packaged files contain the build machine's private identifiers.

The final build takes the source worktree and output folder as parameters (it reads
packaging assets, NSIS script and notices generator from `--source-dir`, so it is not tied
to a particular checkout):

```bash
SRC=/path/to/source-worktree
OUT=/path/to/output-folder
LOADER="$(find "$HOME/.cargo/registry/src" -path '*webview2-com-sys-*/x64/WebView2Loader.dll' | head -1)"
NSIS_ROOT="$HOME/toolchains/nsis-root"
python3 "$SRC/scripts/windows-package.py" --source-dir "$SRC" --out "$OUT" \
  --loader "$LOADER" \
  --makensis "$NSIS_ROOT/usr/bin/makensis" --nsis-root "$NSIS_ROOT"
```

There is one Windows build: the native audio engine is always included and there is no
variant option. The script acquires `/tmp/ytm-local.lock` itself, touches workspace
crates first, builds with `CARGO_BUILD_JOBS=1`, copies the exe out before unlocking,
normalizes mtimes before NSIS and uses `--no-insert-timestamp`.

The portable archive is `vyro-<version>-windows-x64-portable.zip` (folder `VYRO`):
extract anywhere and run `vyro.exe`. The app starts with its own native engine; sign-in
on Windows uses WebView2 and the bundled `WebView2Loader.dll`.

macOS (not shipped; Windows-only final target): `packaging/macos/build-app-bundle.sh`
builds `vyro.app` and `vyro-<version>-macos.zip`; it is legacy/unused.

## Environment variables

Runtime (read by the binary/crates):

| Variable | Effect |
| --- | --- |
| `YTMD_USER_DATA` | Override the user-data directory (default `$XDG_CONFIG_HOME/vyro`, `~/Library/Application Support/VYRO`, or `%APPDATA%\VYRO`). The Linux launcher leaves it to the app; an explicit value still overrides it. |
| `YTMD_LOG_DIR` | Override the log directory (default `$XDG_STATE_HOME/vyro/log` on Linux, `~/Library/Logs/VYRO`, `%APPDATA%\VYRO\logs`). |
| `YTMD_LOG_LEVEL` | Logger level override (e.g. `debug`, `trace`). |
| `YTMD_ALLOW_FILE_SECRETS` | Must be explicitly truthy (`1`/`true`/`yes`) to allow the cleartext `secrets.json` fallback (`0600`) when no OS keyring is available. Any other value keeps the safe refusal. |
| `YTMD_DEMO` | Same as `--demo`: use `DemoApi`/in-memory demo player. |
| `YTMD_TRACE_STARTUP` (also `YTMD_STARTUP_TRACE`, `YTMD_LOG_STARTUP`) | Log startup phase timings (`[startup] ...`). |
| `YTMD_SHUTDOWN_TIMEOUT_MS` | Teardown deadline in milliseconds (default 5000). |
| `YTMD_ICONS_DIR` | Override the icon directory used by the OS layer. |
| `YTMD_DISABLE_UPDATES` | Disable the updater entirely. |
| `YTMD_PACKAGED` | Mark the build as packaged (updater gate; unpackaged builds report updates not configured/disabled). A Windows release build is treated as packaged automatically. |
| `YTMD_UPDATE_FEED_URL` | Base URL of **our own** signed update feed (unset by default; the old Electron app's feed is refused, D-034). Overrides the built-in public GitHub source. |
| `YTMD_UPDATE_PUBLIC_KEY` | Hex Ed25519 public key that signs the update manifest (for the signed feed or the GitHub release's `update-manifest.json`). |

Build-time:

| Variable | Effect |
| --- | --- |
| `YTMD_GIT_COMMIT_HASH`, `YTMD_GIT_BRANCH` | Build identity overrides for `ytm-core`'s `BuildInfo` (also read from git when present). Needed when building from a source archive without `.git`. |
| `YTMD_BUILD_DATE` | RFC 3339 UTC build date override for `BuildInfo`. |
| `SOURCE_DATE_EPOCH` | When `YTMD_BUILD_DATE` is unset, its UTC timestamp is used for the build date (after which `ytm-core` falls back to the git commit timestamp, never the wall clock). |

VYRO uses the public GitHub Releases source for `uintptr64/VYRO` by default in
packaged Windows builds without authentication, or the signed-feed URL/public-key pair
above (D-034, D-054), and never points at the old Electron app's feed.
`ytm-core::BuildInfo` fills version, commit, branch, build date and target at build
time; without git and without overrides ordinary source-archive builds are still
reproducible and report `"unknown"` for the missing identity fields.

## Running tests

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Test groups:

* Normal unit/integration tests: store/schema/migrations, state, log, core,
  companion HTTP/IPC/Socket.IO, Discord IPC against a real Unix socket, lyrics
  against a local server, API client against a local HTTP server, native audio
  engine against generated audio and local fakes, OS pure logic, UI renderers.
* Linux OS tests in `crates/ytm-os/tests/linux_*.rs` spawn a private D-Bus session
  (and a real child process for MPRIS/notifications/shortcuts/autostart/single
  instance). `ytm-app/tests/single_instance_process.rs` and
  `ytm-os/tests/linux_single_instance.rs` run real processes under Xvfb where
  available.
* UI tests run with the egui demo data; no display server is required for the
  unit tests. End-to-end helpers live in `scripts/e2e/`.
* `scripts/tests/docs_consistency_test.sh`, `scripts/tests/packaging_test.sh` and
  `scripts/tests/windows_package_test.py` check the docs, packaging metadata and
  generated third-party notices.

Known test caveats (see `docs/KNOWN-ISSUES.md`):

* Real YouTube playback, Premium, history and discovery are tested only against
  local fake servers and synthetic data.

## What is untested on Windows and macOS

Everything that touches the OS on Windows/macOS is **written and compile-checked
only** (D-018); no machine was available:

* Windows: SMTC media controls, taskbar thumbar buttons and progress bar, global
  shortcuts (`RegisterHotKey`), Windows toast notifications and artwork via
  WinHTTP, autostart `Run` key, named-mutex single instance and named-pipe
  hand-off, `HKCU\Software\Classes\ytmd` protocol registration, `ytmd://` opening
  from a browser, the WebView2 sign-in page, the NSIS installer and its replacement
  of the earlier build, and the first-start copy of old data and sign-in.
* macOS: Now Playing / remote commands, dock menu, menu-bar tray and template
  icon, notifications (only inside a signed `.app` bundle; outside a bundle they
  refuse with a reason), LaunchAgent autostart, bundle protocol registration and
  `open-url` delivery, and the `vyro.app`/ZIP bundle script.
* There are no `.github` workflows, so there is no Rust Windows/macOS build or test
  matrix yet.

The Linux runtime is the only one exercised by tests; even there, real audio,
signed-in accounts, real desktops/trays, and live YouTube playback have not been
verified end to end.
