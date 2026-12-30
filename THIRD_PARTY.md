# Third-party code

The rewrite is GPL-3.0-only, like the application it replaces (`LICENSE` at the repository
root). Nothing in this repository is copied from a differently licensed project at this
point: the crate scaffolding, contracts, store, tests and scripts were written for this
rewrite.

## Read-only references (no code copied)

Two projects were studied for architecture and technique (notes:
`notes/references.md`, section numbers below refer to it). Both are
**MIT**, `Copyright (c) 2026 Carmine Paolino`, so copying would be permitted provided the
notice is retained — but no code, comment block or test was copied. They were read only.

| Project | Commit studied | Licence | What was learned (not copied) |
| --- | --- | --- | --- |
| `crmne/spotifast` | `ba128427d63190434dcaa53534c94767d059f5e0` | MIT | release-profile tuning (references §2.3), atomic writes off the UI thread (§2.5), keyring-on-one-thread pattern (§1) |
| `crmne/zapfast` | `a9992c0363156f2b07de5bf7ff0e125dd617f9b5` | MIT | single-instance command channel (§2.7), bounded image decoding (§2.6) |

## Crates used (from crates.io, unmodified)

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| `serde` | 1.0.230 | MIT OR Apache-2.0 | deriving (de)serialisation for models, events, commands |
| `serde_json` | 1.0.157 | MIT OR Apache-2.0 | the settings document and every JSON wire format |
| `thiserror` | 2.0.24 | MIT OR Apache-2.0 | error enums |
| `keyring` | 4.2.0 | MIT OR Apache-2.0 | OS secret storage (Keychain / Credential Manager / libsecret, KWallet) |

`serde_json` is built with `preserve_order` so that a user's `config.json` keeps its key order
across a write, which makes a diff of the file reviewable.

## Vendored code

| Code | Version | Licence | Where | Used for |
| --- | --- | --- | --- | --- |
| [yt-dlp-ejs](https://github.com/yt-dlp/ejs) solver scripts | 0.9.0 | Unlicense | `crates/ytm-native-audio/vendor/yt-dlp-ejs` | answering the player script's signature and `n` challenges inside QuickJS |
| `meriyah` (bundled in the above) | 7.4.2 | ISC | same | parsing the player script |
| `astring` (bundled in the above) | 1.9.0 | MIT | same | writing the reduced script back out |
| [winit](https://github.com/rust-windowing/winit), **patched** | 0.30.13 | Apache-2.0 | `third_party/winit` | the window and event loop; patched against the Windows keyboard-layout deadlocks, see `third_party/winit/WINDOWS-KEYBOARD-PATCH.md` |

Source URL, sizes, SHA-256 and the full notices are in that folder's `NOTICE.md`.
The notices are also part of the script text compiled into the binary.

## Assets

Application icons and fonts live in `assets/icons/` and `assets/fonts/`. They are part of
this repository (GPL-3.0-only, same as the app) and are not third-party additions beyond
the font families listed below.

One third-party family is added: Inter 4.1 (`assets/fonts/Inter-{Regular,Medium,SemiBold,Bold}.ttf`,
unmodified static files from the official release, SIL OFL 1.1, licence in `Inter-OFL.txt` beside
them, https://github.com/rsms/inter), the interface face of the Rust app.

The UI icon set is Google Material Symbols Rounded from
https://github.com/google/material-design-icons (commit `10ecc14790612ca8fd164e3f4ffe9c16fc50d5b7`,
Apache License 2.0; copyright 2026 Google LLC; licence in
`assets/fonts/MaterialSymbols-LICENSE.txt`). Two static subsets are bundled:
`MaterialSymbolsRounded-Outlined.ttf` (`FILL=0`) and `MaterialSymbolsRounded-Filled.ttf`
(`FILL=1`), instantiated at `wght=400`, `opsz=24`, `GRAD=0` and subset to the interface's
59 Material Symbols code points. They are loaded locally with `include_bytes!`; the app makes
no network request for icons. The font names and Apache-2.0 attribution are preserved in the
font tables and their licence text is included in the packaged third-party notices.

## Adding a dependency

Any new dependency must be recorded here with its version and licence before it is merged, and
must be MIT/Apache-2.0/BSD/ISC-compatible. A GPL-3.0-compatible copyleft dependency is acceptable
for this application but must be called out explicitly, because it constrains reusers of the
crates.

### Added by `ytm-os` (D-Bus, Win32/WinRT, AppKit/MediaPlayer, HTTP)

All target-gated in `crates/ytm-os/Cargo.toml`: a Linux build never compiles the Windows or
macOS crates and vice versa. Again unmodified from crates.io.

| Crate | Version | Licence | Target | Used for |
| --- | --- | --- | --- | --- |
| `zbus` | 5.19.0 | MIT | Linux | MPRIS (`org.mpris.MediaPlayer2`), the `StatusNotifierItem` tray + `com.canonical.dbusmenu` menu, `org.freedesktop.Notifications` toasts |
| `x11rb` | 0.13.2 | MIT OR Apache-2.0 | Linux | `XGrabKey` global shortcuts on X11 (`default-features = false`, pure-Rust connection, no libxcb, no unsafe) |
| `ureq` | 3.6.0 | MIT OR Apache-2.0 | Linux | the notification artwork fetch (`default-features = false`, rustls, no gzip) |
| `windows` | 0.62.2 | MIT OR Apache-2.0 | Windows | SMTC (`ISystemMediaTransportControlsInterop`), taskbar `ITaskbarList3` thumbar buttons and progress, `RegisterHotKey`, `Shell_NotifyIconW`, named mutex + named pipe, `HKCU\…\Run` login item, WinHTTP, toast XML |
| `objc2` | 0.6.5 | MIT | macOS | the Objective-C runtime bindings and `define_class!` |
| `objc2-foundation` | 0.3.2 | MIT | macOS | `NSString`/`NSArray`/`NSDictionary`/`NSNumber`/`NSURL` |
| `objc2-app-kit` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | macOS | `NSStatusItem`, `NSMenu`, `NSImage`, `NSWorkspace`, `NSApplication` (Dock menu) |
| `objc2-media-player` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | macOS | `MPNowPlayingInfoCenter`, `MPRemoteCommandCenter` |
| `objc2-user-notifications` | 0.3.2 | Zlib OR Apache-2.0 OR MIT | macOS | `UNUserNotificationCenter` song-change notifications |
| `block2` | 0.6.2 | MIT | macOS | the Objective-C blocks `MPRemoteCommand` handlers are registered as |

Two notes for the licence review: `objc2-app-kit`, `objc2-media-player` and
`objc2-user-notifications` are triple-licensed *Zlib OR Apache-2.0 OR MIT*, so the
Apache-2.0/MIT option applies; nothing here is copyleft.

### Added by `ytm-companion` (HTTP, realtime, mDNS)

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| `tokio` | 1.55.0 | MIT | the server's runtime; `rt-multi-thread`, `net`, `time`, `sync`, `macros` only |
| `axum` | 0.8.9 | MIT | the REST routes and the socket upgrade (`http1` + `tokio`, no TLS: the server is loopback-only) |
| `socketioxide` | 0.18.3 | MIT | Socket.IO protocol v5 / Engine.IO v4 wire compatibility for existing clients |
| `sha2` | 0.11.3 | MIT OR Apache-2.0 | SHA-256 of authorization tokens (only the digest is stored) |
| `subtle` | 2.6.1 | BSD-3-Clause | constant-time token comparison |
| `getrandom` | 0.4.4 | MIT OR Apache-2.0 | tokens, codes, UUIDs (a CSPRNG, never `rand`) |
| `socket2` | 0.6.7 | MIT OR Apache-2.0 | binding the listener and reading the actual bound port |
| `if-addrs` | 0.16.0 | MIT OR BSD-3-Clause | candidate addresses for the mDNS advertisement |
| `hostname` | 0.4.2 | MIT | the mDNS service instance name |
| `tokio-tungstenite` | 0.30.0 | MIT | **tests only**: a real Engine.IO/Socket.IO websocket client |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 | **tests only**: sink/stream helpers for that client |

### Added by `ytm-discord`

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| `getrandom` | 0.4.4 | MIT OR Apache-2.0 | Discord IPC nonce UUIDs |

### Added by `ytm-lyrics`, `ytm-update` and the Linux notification artwork fetch

One HTTPS stack for the whole workspace, declared once in the root `Cargo.toml`.

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| `ureq` | 3.6.0 | MIT OR Apache-2.0 | blocking HTTPS with rustls; built `default-features = false, features = ["rustls-no-provider", "rustls-webpki-roots"]` — no gzip (so a response cannot be a decompression bomb) and no aws-lc-rs |
| `rustls` | 0.23.49 | Apache-2.0 OR ISC OR MIT | TLS with the `ring` provider, configured explicitly per agent |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | the rustls crypto provider, Ed25519 update-manifest signatures, and SHA-256 |
| `sha2` | 0.11.3 | MIT OR Apache-2.0 | the downloaded archive's SHA-256 |
| `hex` | 0.4.3 | MIT OR Apache-2.0 | hex digests in the update manifest |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 | ZIP entry CRC verification before staging an update |
| `miniz_oxide` | 0.9.1 | MIT OR Zlib OR Apache-2.0 | DEFLATE for the update ZIP (pure Rust, no C toolchain) |

`ring` is the whole reason this stack is configured by hand: ureq's default `rustls` feature
selects aws-lc-rs, which needs cmake and nasm to build for Windows. Every agent therefore names
the `ring` provider explicitly through `TlsConfig::unversioned_rustls_crypto_provider`, because
the workspace builds ureq with `rustls-no-provider` (see `docs/DECISIONS.md`, D-029).

The licence review note: `ring` is `Apache-2.0 AND ISC`, and `subtle` and `if-addrs` offer
BSD-3-Clause. All are permissive and GPL-3.0-compatible. Nothing added here is copyleft.

### Added by `ytm-ui` (native egui shell)

`ytm-ui` depends on `egui` and `eframe` with **glow only** (`default-features = false`,
features `glow`, `default_fonts`, `x11`, `wayland`); no wgpu feature is enabled. Both are
unmodified from crates.io.

| Crate | Version | Licence | Used for |
| --- | --- | --- | --- |
| `egui` | 0.38.1 | MIT OR Apache-2.0 | immediate-mode native UI widgets and painting |
| `eframe` | 0.38.1 | MIT OR Apache-2.0 | native window/event loop around egui with the glow OpenGL renderer |
| `egui_glow` / `glutin` / `glow` / `winit` / `epaint` / `ecolor` | 0.38.1 / 0.32.3 / 0.17.0 / 0.30.13 / 0.38.1 / 0.38.1 | MIT OR Apache-2.0 (all permissive) | transitive rendering/windowing stack of eframe's glow feature |

No code was copied from the MIT reference projects or from the gate-b prototype; the shell
was written for this rewrite. The MIT notices of the reference projects are therefore not
required, but their measured design lessons (glow only, bounded caches, cached first frame)
are recorded in `docs/ARCHITECTURE.md` and `docs/DECISIONS.md`. `Cargo.lock` also resolves
eframe's optional wgpu/accessibility graph; those optional crates are not built by
`ytm-ui`'s feature set.
