# Vyro

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/icons/vyro-tray-white.svg">
  <img alt="Vyro logo" src="assets/icons/vyro-tray-black.svg" width="96">
</picture>

Vyro is an unofficial, Windows-first desktop player for YouTube Music. It has
its own native audio engine and a native egui interface; it does not embed a web
player. On Windows the only page it opens is Google's sign-in page, inside the
app window with WebView2.

![Vyro Home page with live YouTube Music content](docs/images/user-guide/home.png)

## Features

* **Browsing:** Home (Quick picks, New releases, Your genres, Discover mixes),
  Explore, Search, Library (Songs, Albums, Artists, Playlists, Uploads,
  Podcasts), editable playlists, artist and album pages, History and Queue.
* **Playback:** own audio engine, audio quality and Premium quality while
  signed in, song transitions (Off, Gapless, Smart, Crossfade), true-level
  volume, a sleep timer, and **Bring back my last song** / **Start it paused**.
* **Lyrics:** timed and plain lyrics, with auto-scroll and click-to-seek.
* **Recommendations:** learned on this PC only, with a queue that can fill
  itself and top up near the end; **Add plays to my YouTube history** is on by
  default while signed in.
* **Desktop integration:** tray and miniplayer, **Keep playing in the tray when
  closed**, **Open Vyro at sign-in**,
  **Tray icon colour** (Linux), **Song progress on the taskbar button**, **System
  media controls**, global shortcuts and `ytmd://` links.
* **Remote control and presence:** optional **Remote control by other apps**
  (local HTTP and realtime API on `127.0.0.1:9863`, plus a framed local IPC
  socket), with **Let web pages reach it**, **Accept a new app** and **Apps with
  access**; optional **Show my song on Discord**, whose button says **Listen on
  YouTube Music**.
* **Packages:** Windows x64 installer and portable zip, and Linux `.deb`,
  `.rpm`, portable archive and optional AppImage.

## Getting started

Requirements, build commands, packaging and tests are in
[docs/BUILDING.md](docs/BUILDING.md). User documentation is in
[docs/USER-GUIDE.md](docs/USER-GUIDE.md). Known limits are in
[docs/KNOWN-ISSUES.md](docs/KNOWN-ISSUES.md).

Downloads, release notes and version history are published in
[GitHub Releases](https://github.com/uintptr64/Vyro/releases).

## Warning

Playing music with Vyro's own player is against YouTube's terms, with or without
Premium. The app shows no ads, and an account or IP address can be limited or
blocked. It can also stop working when YouTube changes. YouTube playback has
been tested only against local fake servers, not against YouTube itself.

## Licence

Vyro is free software under the GPL-3.0-only licence (see `LICENSE` and
`THIRD_PARTY.md`).

Based on YTMDesktop, GPL-3.0.
