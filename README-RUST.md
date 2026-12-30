# VYRO — Rust workspace

VYRO is an unofficial, Windows-first desktop player for YouTube Music with its
own native audio engine and a native egui interface. This repository contains
the Rust workspace; `crates/ytm-app` builds the `vyro` binary.

## Crates

| Crate | Role |
| --- | --- |
| `ytm-core` | UI-neutral models, commands, events, identity |
| `ytm-store` | settings store, schema, migrations, secrets |
| `ytm-state` | persisted runtime state (window bounds, last track) |
| `ytm-api` | Music API contract, InnerTube client, offline demo API |
| `ytm-ui` | view model, routes, theme and egui shell |
| `ytm-host` | window host (Direct3D 11 on Windows, glow elsewhere) |
| `ytm-native-audio` | native audio engine (decode, streaming, playback) |
| `ytm-signin` | sign-in flow and stored sign-in |
| `ytm-companion` | local remote-control server (HTTP, Socket.IO, IPC, mDNS) |
| `ytm-discord` | Discord Rich Presence |
| `ytm-lyrics` | timed and plain lyrics |
| `ytm-os` | tray, media controls, shortcuts, notifications, autostart, deep links |
| `ytm-update` | auto updater (public GitHub Releases, signed manifest) |
| `ytm-recommend` | local recommendation engine |
| `ytm-log` | file logging and redaction |
| `ytm-app` | the `vyro` binary and app wiring |

## Build and test

Requirements, build commands, packaging and tests are in
[docs/BUILDING.md](docs/BUILDING.md). Architecture and design decisions are in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and
[docs/DECISIONS.md](docs/DECISIONS.md); user documentation is in
[docs/USER-GUIDE.md](docs/USER-GUIDE.md).

```bash
cargo run -p ytm-app                 # native app
cargo run -p ytm-app -- --demo       # offline demo data and player
cargo test --workspace
```

## Licence

GPL-3.0-only; see `LICENSE` and `THIRD_PARTY.md`.
