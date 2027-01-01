# VYRO — User Guide

VYRO is an unofficial, Windows-first desktop player for YouTube Music with its
own native audio engine and egui interface. It has no web player; on Windows the
only page it opens is Google's sign-in page, inside the app window with WebView2.

> **What has been tested:** Linux automated tests with synthetic/demo data and
> local fake servers. **YouTube playback, Premium, history and discovery have
> only been tested against a local fake server, never against YouTube itself.**
> **The previous build ran on your Windows PC with your account; the changes in
> this one have not.** Signing in with a real Google account, Premium, history
> reporting, real likes and playlist changes, uploads, discovery against the
> real service and long playback sessions in this build have **not** been tried
> yet.

## Playback

The app plays music with its own engine; there is no web page or web view. Using
the app is against YouTube's terms of service: your account or IP address may be
blocked or limited. It shows no ads and it can stop working when YouTube changes.
When you are signed in and Premium quality is on (the default), every song is
requested with your account. With it off, public songs are requested signed out.
Signing in also lets the account be used for your uploaded songs and YouTube
history reporting. If YouTube shows a bot check, account warning or block,
playback, suggestions and history reporting stop and stay stopped until you
press **Reset** in Settings -> Playback.

Under **Settings -> Playback**:

* **Audio quality**: quality level, format, **Premium quality** (signed in only,
  on by default, only with Best available), Prefer album versions, and a **Now playing:** line showing the real format (for example
  `Opus · 141 kbps · 48 kHz`). An older settings file whose Premium switch was
  never touched is turned on once; a switch you turned off stays off, and
  switching it on again asks for confirmation ("Turn on").
  With Premium on and an account signed in, every song is asked for with your
  account and plays from that Premium stream only: the app does not fall back to
  the signed-out stream. While it is fetched, the player bar shows
  "Preparing Premium..." after about 0.7 seconds. If the stream cannot be had,
  playback pauses with a plain message (for example "The rest of this song
  couldn't be loaded. Press play to try again.", "YouTube asked to slow down.
  Wait a moment, then press play.", "Still checking your account. Press play to
  try again.", "YouTube changed its player, so Premium songs can't play until
  the app is updated.") and is not retried in a loop. Three songs in a row
  without a Premium format switch Premium off until restart.
* **Song transitions**: Off, Gapless, Smart (default) or Crossfade, with a 1-12
  second fade length (shown as Longest fade for Smart). Inside an album in order
  all joining modes are gapless.
* **Recommendations**: **Fill the queue with recommendations** (on by default),
  **Learn from what you play** (on by default; everything stays on this PC) and
  **Reset recommendations**.
* **Add plays to my YouTube history**: on by default while signed in. A play is
  reported once after 30 seconds of listening or half the song, whichever comes
  first; seeking never counts. Turn it off to listen privately.
* **Sleep timer**: the moon button in the player bar (shown when the window is at
  least 860 points wide) offers Off, 15, 30, 45 or 60 minutes. It pauses at the
  end and never starts music.

Radio and long lists request another page near the end (up to 1000 entries), so
they keep going longer, but they can still end if YouTube returns no more or you
are offline.

## Getting started on Linux

The Linux packages are built by `packaging/` (see `docs/BUILDING.md`):

* Debian package: `vyro_<version>_<arch>.deb`
* RPM package: `vyro-<version>-1.<rpm-arch>.rpm`
* Portable archive: `vyro-<version>-linux-<arch>.tar.gz`
* AppImage: `vyro-<version>-<arch>.AppImage` when `appimagetool` is
  available at build time

After installing the `.deb`, start `vyro`. The launcher only execs the binary;
the app picks its own config folder `$XDG_CONFIG_HOME/vyro` (or
`~/.config/vyro`). A portable archive runs by extracting it and starting
`vyro/vyro`.

Runtime libraries on Debian/Ubuntu are listed in `docs/BUILDING.md`.

Useful command-line options:

* `vyro --version` / `-V` — print the version
* `vyro --help` / `-h` — print help
* `vyro --print-config-path` — print the `config.json` path in use
* `vyro --check` — load settings and report what would start
* `vyro --hidden` (also `--start-hidden`, `--minimized`) — start without
  showing the main window (tray only)
* `vyro --demo` or `YTMD_DEMO=1` — use the offline synthetic data and
  fake player for previews. **Development builds only:** release builds refuse
  `--demo`/`--offline`/`YTMD_DEMO` with exit code 2, and the preview binaries
  the development preview binaries refuse to run in release builds.
* `--diagnose` — measure scrolling, frame times, CPU and memory for about a
  minute, write `ytm-diagnose-report.txt` beside the executable (or in the data
  folder when that is read-only) and quit. Do not touch the mouse or keyboard
  while it runs; it scrolls Home and the library by itself. Numbers only.
* `--no-taskbar`, `--no-media-controls`, `--no-tray`
  (Windows) — leave one part of the desktop integration out to find what a
  fault comes from. A part that is off is never installed, and the first line of
  the log says what is on.

## Main window at a glance

![Main window showing live YouTube Music Home content (signed out)](images/user-guide/home.png)

*The screenshots in this guide are 1600 x 900 captures of VYRO signed out with
live public YouTube Music content; no account or demo data is shown.*

The window has a custom title bar and one top bar. **Home** sits at its left
end, above the sidebar button at the top of your library. Beside it are
Back/Forward and the page tabs **Explore**, **Library**, **History** and
**Queue**; the search box stays in the middle at every window size, with
Settings and your account on the right. The app has one dark theme. A player bar runs along the bottom. The first frame
draws the shell; page content follows as data arrives. When idle, the window
does not request repaints.

The sidebar now holds only your library: **Liked songs** and every playlist,
with a name filter, **New playlist**, a play button and a tiles/rows switch. It
can be collapsed to a strip or dragged wider; on a narrow window it opens over
the page. Playlists load a page at a time as you scroll and only the rows in
view are laid out. Clicking a playlist in the sidebar opens its page; the play
button in the middle of its cover plays it. A **Chill | Focus** switch in the
sidebar changes the list: **Chill** shows your library; **Focus** lists
community focus playlists and puts a Focus shelf at the top of Home without the
loud shelves.

Click the account avatar to open the account menu; **Sign out** asks for
confirmation before signing you out.

The player bar shows the current track, progress and seek bar, play/pause,
previous/next, shuffle, repeat, volume, like, lyrics and queue
buttons. On narrow windows the volume rail collapses.

## Signing in and account states

Click **Sign in** and Google's own sign-in page opens inside the app's window
(Windows only). The bar above it shows the real host name of the page and a
**Cancel** button. When YouTube Music has loaded and your account is confirmed, the
page closes and its WebView2 processes end. The app keeps the sign-in in the operating
system's protected storage, and keeps the page's own browser profile (private to this
app) so that it can renew the sign-in later without asking you; when it has to, it loads
YouTube Music for a few seconds in a view you don't see, without playing anything. If
Google wants you to confirm something, a bar at the top says so; the sign-in page opens only when you click **Sign in** there, and a dismissed bar stays away for an hour. WebView2 may offer
to save your password in that private profile; nothing is saved unless you agree. If you
were signed in on the earlier build, VYRO copies the stored sign-in on first start and it
should carry over; check the account picture. If it does not, click **Sign in** once more.
After the first successful sign-in, the `webview` profile of the first build is deleted.

Signing in needs Microsoft's WebView2 Runtime; without it the app says so and
links Microsoft's download page. Company accounts that sign in through another
provider's page are not supported: such a page is not opened in the app.
**Sign out** from the account menu deletes the stored sign-in and that browser profile
(including any saved password); no page is needed.

*Verified in tests with synthetic data:* account menu and avatar, sign-out
confirmation, signed-out and sign-in-expired pages, and the two account checks
below. *Not yet tried:* real account details, real likes and playlist changes,
account switching and long use.

The app distinguishes these account states:

* **Signed out** — library and history invite you to sign in; public pages such
  as Home, Explore, Search, albums and playlists remain readable. The sidebar
  shows **Sign in** only when you are signed out or your sign-in has expired.
* **Sign-in expired** — library and history say “Your sign-in expired” and offer
  **Sign in**; the sidebar shows **Sign in** and the top bar shows **Sign in again**.
* **Checking your account** — a banner says “Checking your account…” and “You can
  browse and play. Likes and playlist changes are off until your account is
  confirmed.”
* **Signed in, but the account could not be confirmed** — a banner says
  “Signed in, but the account could not be confirmed” and offers **Try again**.
  You can browse and play. Likes and playlist changes are off until your account
  is confirmed.
* **Account details could not be confirmed** — the banner says “We couldn't
  confirm your account details. You can browse and play, but likes and playlist
  changes are off until you try again.” **Try again** checks again.

In every blocked state, disabled change buttons (like, save, subscribe, playlist
edit/delete, add-to-playlist, create playlist) show why on hover. They stay off
until the account is usable. When you are signed in, signing out is in the account
menu (not the sidebar), and it asks for confirmation first.

## Pages

### Explore

Explore has its own sidebar
entry (separate from Search) and shows **New releases**, **Charts**, and
**Moods & genres**, with detail pages that reuse the same card shelves:

![Explore with live YouTube Music releases, charts and genres](images/user-guide/explore.png)

Explore's signed-out response shape was checked against five saved public
response fixtures; those requests are not made while browsing these saved views.
YouTube Music sometimes returns different sections by region/account; unknown
sections are skipped rather than breaking the page.

### Home

Home opens with a greeting and these cards:

* **Quick picks**: up to 8 playlists and albums played here, then YouTube's picks.
* **New releases**: new albums and singles, artists you follow and play most first.
* **Your genres**: built from what you listen to on this PC. It fills up over
  time and may be empty at first; until a genre is clear, YouTube's own mixes
  show under **Made for you**.
* **Discover**: up to 6 mixes made each day from what you listen to here, each
  with a reason.

Clicking a card opens its playlist, album or mix. **Like** is the real YouTube
like; **Add to playlist** opens the normal dialog.

Use **Not interested** in a song's menu to keep it from being suggested or
queued. On the song that is playing it skips to the next one at once, and Undo
clears the mark; Undo does not go back. On a paused song it only marks it. On a
queue row it removes that song from the queue.

Recommendations learn only on this PC under `recommendations/<account>/`. At most
30 discovery requests are sent an hour and suggestions can take time after a
restart (the next refresh normally waits up to 30 minutes; failed refreshes wait
5, 10, 20 then 30 minutes).

With an empty queue at start and **Fill the queue with recommendations** on, 20
songs are selected and paused; nothing starts sound by itself. With fewer than 5
songs left while playing (and no radio continuation) 10 more are added. When the
last song ends, or Next is pressed with nothing after it, recommendations are added
and the first one plays so music keeps going. Your own added songs go before
automatic ones. After **Clear queue** the song keeps playing and new
recommendations follow when it ends. Top-up and end-of-queue filling are off with
either switch, for radio, while offline or stopped, or while repeat is on.

### Search

![Search for Daft Punk with live YouTube Music results](images/user-guide/search.png)

Search has one search field (the top-bar field is hidden on the Search page),
debounces typing, and offers All, Songs, Videos, Albums, Artists, Playlists,
Podcasts and Episodes filters. In **All**, songs/videos/episodes/uploads appear
as compact rows with duration and actions; albums, artists, playlists and
podcasts appear as cards. Empty results offer **Search all** when a filter is
active.

### Library

![Signed-out Library showing the sign-in prompt, tabs and filter](images/user-guide/library.png)

Library has tabs for Songs, Albums, Artists, Playlists, Uploads and Podcasts.
Songs and Uploads use virtual track rows; the other tabs use a virtual card
grid. Above the list you can type a filter and choose a sort order (Recently
added, Title, Artist, Album, Duration). Sorting and filtering are cached, so
idle frames do not re-sort or rebuild the list.

The lists are built for large libraries: only visible rows/cards are laid out
and only visible artwork is requested. Tests cover 5,000 liked songs, a
2,000-track playlist, 500 albums, a 5,000-entry history and a 1,000-entry queue.
When you scroll near the end of a page that has more results, the next page is
requested once automatically; the **Load more** button also remains available.

### Playlist

![Public YouTube Music playlist Dance Hits with live tracks](images/user-guide/playlist.png)

Playlist pages have a cover, title, owner, description, count/duration, **Play**,
**Save**, like and, for your own playlists, **Delete playlist** (with a
confirmation step). Editable playlists mark rows with a hint; the row menu
allows Move up, Move down and Remove from playlist. Like buttons on tracks and
playlists show the liked state. When likes and playlist changes are off, the related controls are
disabled and explain why.

### Artist, Album, History and Queue

![Album page for Random Access Memories by Daft Punk](images/user-guide/album.png)

Artist pages show the artist header, popular tracks and release shelves. Album
pages have a cover, metadata, Save/like actions and a virtual track list (with a
**No tracks on this album** empty state). History is grouped by date and only
lays out visible rows. Queue shows the current track and the up-next entries in
the order the player will play them. Drag a row by its cover to move it, or use
Move up, Move down and Remove from queue in its context menu. Played songs leave
the queue page. Playback and queue controls stay available while likes and
playlist changes are off. Radio and long lists ask for another page near the end;
the queue can still end if YouTube sends no more.

### Lyrics

Timed lyrics highlight the current line and scroll to keep it centred. Long
lines wrap inside the lyrics column, and right-to-left lines are shaped in
reading order. If you scroll manually, automatic scrolling pauses and an
**Auto-scroll paused** notice appears with a **Follow lyrics** button; click it to
resume following. Plain lyrics are also supported. A track with no lyrics shows
**No lyrics available**; an empty document shows an appropriate empty state.
Lyrics can also be clicked (or activated with Enter/Space) to seek to that line.

## Empty, loading, error and offline states

Every page has a loading skeleton and an empty state tailored to the page (for
example “No liked songs yet”, “No listening history yet”, “Queue is empty”,
“No tracks in this playlist”). Request errors show a plain message and **Try
again**. Losing the connection shows **You're
offline** with **Try again**; if cached content is available the app can show an
offline banner over it. Signed-out and sign-in-expired pages use the sign-in
prompt described above.

## Windows packages and names

Windows builds are unsigned test/rehearsal packages: the installer is
`VYRO-0.8.2-windows-x64-setup.exe` and the portable zip is
`VYRO-0.8.2-windows-x64-portable.zip` (extract the `VYRO` folder). Both contain
`vyro.exe` with the native engine. The installer is per-user under
`%LOCALAPPDATA%\Programs\VYRO`, creates the Start-menu entry `VYRO` with the
`VYRO.Desktop` AppUserModelID used by the taskbar, and replaces
the earlier build of this app (Magpi 0.7.x and the older `ytmdesktop-rs` build): it
closes the old app (or asks you to quit it first), removes its program files and
shortcuts, moves the start-at-sign-in entry and the `ytmd://` registration, and keeps
the old data. It never touches the old Electron app or its `%APPDATA%\YouTube Music
Desktop App` folder. On first start VYRO copies settings, history, recommendations and
sign-in from the previous `%APPDATA%\Magpi` folder (and the older
`%APPDATA%\ytmdesktop-rs` folder) to `%APPDATA%\VYRO`, checks the copy, and keeps
the old folders as backups; if the copy fails the old data is untouched and it
retries on the next start.
Sign-in should carry over; check the account picture.

The portable zip runs `vyro.exe` directly (no `.cmd` launcher); create/remove the
Start-menu shortcut from Settings -> About. **Nothing here was tried on a real
Windows PC for this build**, and YouTube playback has only been tested against a
local fake server. The taskbar thumbnail buttons and progress now run on their own
thread (never tried on real Windows), and the keyboard-language switch (Win+Space)
and lock/unlock are patched in the bundled window library but not yet tried on real
Windows. Use `vyro.exe --diagnose` to write `ytm-diagnose-report.txt` (about a
minute, hands off the mouse) and `--no-taskbar` / `--no-media-controls` /
`--no-tray` to leave one part out when hunting a freeze.
See `KNOWN-ISSUES.md`.

## Settings, miniplayer and other windows

The app shell mounts the native settings view as an in-window modal over the
page area (the player bar stays visible). Authorization approval, integration
errors, the changelog and the updater are dialogs inside the main window; the
miniplayer is the only other window. These are covered by UI tests with synthetic
data; this pass did not re-run live service flows or Windows window behaviour.
Settings cover general/playback/integrations/shortcuts/about. General includes
**Keep playing in the tray when closed**, **Open VYRO at sign-in**,
**Tray icon colour** (Linux) and Graphics mode
(Windows). Playback includes Audio quality (with Premium quality and the real
playing format), Song transitions, Recommendations (Fill the queue with
recommendations, Learn from what you play, Reset recommendations), **Bring back my
last song**, **Start it paused**, **Song progress on the taskbar button**
(Windows) and **Add plays to my YouTube history**. Integrations include
**Remote control by other apps**, **Let web pages reach it**, **Accept a new
app**, **Apps with access**, **Show my song on Discord** and **System media
controls**. Settings live in VYRO's own `vyro` config directory; the previous `magpi`
folder and the older `ytmdesktop-rs` folder are copied on first start and kept as
backups.

### Volume

Volume is the listening level: 50 % is about half as loud as 100 %, 25 % about a
quarter, 0 is silence, and 100 % is full listening level (after loudness
normalization when it is on). The mouse wheel steps 2 %, arrow keys, media keys
and remote controls 5 %; the value shows above the knob while it changes. A
volume saved by an earlier version is moved once to the position that sounds the
same.

### Loudness normalization

Settings -> Playback -> **Loudness normalization** is on by default and targets
**-14 LUFS** integrated loudness (adjustable from -20 to -10 LUFS). It is
**boost-only**: quieter songs are raised towards the target, while songs already
at or above the target play unchanged. There is no compressor or limiter and
louder songs are never turned down. A boost is capped at +24 dB and by the
measured peak headroom, so a boosted peak stays below full scale; the status
line under the controls shows the target, the current track's measured loudness
and the boost in dB. Turn the switch off to play every song at its own level.

Normalization applies to every playback path: songs and podcasts, speed changes
(gain is independent of speed), gapless and crossfade transitions (each track
uses its own gain before mixing), seeks, retries and quality changes (the
track's measurement is reused), and the `--native-check` playback check. Live
streams cannot be measured ahead, so they use a rolling measurement that
updates as blocks arrive. A short decoded prefix is measured before the first
sound (and kept as the playback head); longer tracks keep measuring while
decoding ahead. Tested with generated audio on Linux only, not yet on Windows
or real audio devices.

### Bring back my last song

Settings -> Playback -> **Bring back my last song**: "When you open the app,
your last track comes back where you stopped." It works signed in or out. The
track, position, queue and volume are saved every few seconds while music plays,
so they survive the app being closed by force. With **Start it paused** on,
nothing plays until you press play; the saved queue, including your own changes
to it, is handed back to the player. Signing out or switching accounts forgets
the saved track.

## Removed: Classic view

The app has no page view. Custom CSS, page zoom and "always show volume slider"
only changed that page and are no longer offered; their stored values are still
loaded and kept in `config.json`. Last.fm scrobbling was also removed; its old
settings and stored session secret are dropped on upgrade.

## Remote control, Discord and shortcuts

These sections describe current code and automated-test limits; none of these
live network flows were re-tested in this pass.

### Remote control by other apps

Disabled by default (`integrations.companionServerEnabled = false`). When
enabled it binds `127.0.0.1:9863` (this computer only) over HTTP, with Socket.IO-compatible realtime at
`/api/v1/realtime` (WebSocket, no HTTP-polling fallback), CORS wildcard by
default (the **Let web pages reach it** switch turns it off; when off, same-origin
is enforced for auth/Socket.IO), `Host` header validation, token auth via a
4-digit code and native Allow/Deny prompt, and a local connection and network
discovery. **Accept a new app** controls the 4-digit approval window; **Apps with
access** lists authorized apps and lets you revoke them. Companion tokens are
stored securely in your system password manager (or the opt-in file store).
Turning it off starts no network or local listener. Playlists need you to be
signed in. Real third-party clients have not been tested.

### Discord Rich Presence

Disabled by default (`integrations.discordPresenceEnabled = false`). The switch
is **Show my song on Discord**. When enabled it talks to Discord on your computer
(not to Discord's servers), uses the original client id, sends Listening activity
with track/artist/time/artwork and a **Listen on YouTube Music** button, debounces
updates, clears after 30 s paused, and reports failures for Retry in settings.
Windows uses the named pipe and is compile-checked only.

### Global shortcuts

Ten global shortcuts can be configured (Play/Pause, Next, Previous, Thumbs Up,
Thumbs Down, Increase/Decrease Volume, Mute, Toggle Shuffle, Toggle Repeat) as
shortcut strings stored under `shortcuts.*`. On X11 the desktop integration
registers real grabs; on Wayland global shortcuts report **Not supported** with an
explanation (the GlobalShortcuts portal is not used; use media keys/MPRIS or the
app's own controls). Windows/macOS backends are compile-checked only.

## Moving from the earlier build

VYRO keeps its own `vyro` data folder. On first start it copies settings,
history, recommendations, resume state, cache and sign-in from the previous
Magpi folder beside it (`%APPDATA%\Magpi` on Windows, `~/.config/magpi` on
Linux, `~/Library/Application Support/Magpi` on macOS) and from the older
`ytmdesktop-rs` folder (`%APPDATA%\ytmdesktop-rs`, `~/.config/ytmdesktop-rs`),
checks the copy, and keeps the old folders as backups. If the copy fails, the old
data is untouched and VYRO tries again on the next start. The old stored sign-in
(including the file-secret fallback and OS keyring entries) is copied too, so you
should still be signed in; check the account picture. A newer VYRO sign-in is
never overwritten, and signing out removes the old sign-in copies as well.

On Windows the installer closes the old app (or asks you to quit it first),
removes its program files and shortcuts, moves the start-at-sign-in entry and
the `ytmd://` registration, and keeps the old data. The old Electron app and
its own folder are never touched.

Old Electron `safeStorage` ciphertext secrets, if any, are quarantined to
`config.json.safe-storage-backup`; re-authorize companion apps instead.
Set `YTMD_USER_DATA=/path/to/folder` to use another data folder.

VYRO also looks once for settings left by the old Electron app in the
sibling `youtube-music-desktop-app` folder. When it finds a readable file, it
asks before copying the matching settings and custom CSS, and leaves the old
folder exactly as it was. Once that question has been answered it is not asked
again, including when the folder was copied from the build before the rename.

## Files and logs

Under `~/.config/vyro` (or `$XDG_CONFIG_HOME/vyro`):

* `config.json` — settings (compatible keys, saved safely, one-time backup
  `config.json.pre-rewrite.bak` when first changing an existing file).
* `secrets.json` — only with `YTMD_ALLOW_FILE_SECRETS=1` when no OS keyring is
  available; mode `0600`, cleartext with a warning inside.
* `config.json.safe-storage-backup` — quarantined old-app encrypted secrets.
* `migration.json` — written after the first-start copy from the old folder was
  checked; `migration.pending` is left when a copy failed and is retried next start.
* `home-cache.json` — bounded fail-open home snapshot for the first frame.
* `page-*.json` — bounded per-page snapshots (Explore, Library, History and
  hashed album/playlist pages), tied to the account key, shown at once and
  refreshed quietly; removed on sign-out and account changes.
* `recommendations/<account>/` — local recommendation learning
  (`recommend.json`), automatic-queue marks (`app.json`) and the PC-wide 30-per-hour
  discovery request counter (`requests.json`). Never sent anywhere; a damaged
  `requests.json` blocks discovery requests for an hour. `Reset recommendations`
  deletes the learning data but does not clear that counter.
* `webview/` — left over from the first build (its web page data and sign-in).
  The app no longer reads or writes it. Treat it as private.

On Windows the data folder is `%APPDATA%\VYRO` (override with
`YTMD_USER_DATA`) and the log is `%APPDATA%\VYRO\logs\main.log`
(override with `YTMD_LOG_DIR`). The cache folder is
`%LOCALAPPDATA%\VYRO\cache`.

Logs are in `$XDG_STATE_HOME/vyro/log/main.log` (or
`~/.local/state/vyro/log/main.log`) on Linux, overridable by
`YTMD_LOG_DIR`. Logs are owner-only, redact URL paths and secret-shaped values,
and the first line names which start switches are on. Update staging uses the
app cache folder (`$XDG_CACHE_HOME/vyro`).

## Troubleshooting

* **A track doesn't play:** the app says why. Press play to try again after a
  connection or audio device problem.
* **Premium is off or stopped:** the status line in Settings -> Playback -> Audio
  quality says why. Check you are signed in and Quality is Best available. With
  Premium on, songs play from the Premium stream only and pause with a plain
  message if it cannot be fetched. Three songs without a Premium format turn it
  off until restart; a bot check, account warning or block stops playback and
  reporting until Reset.
* **A freeze or hang on Windows:** start the app with one part left out
  (`--no-taskbar`, `--no-media-controls`, `--no-tray`) and
  check the first line of the log. For scrolling or frame-rate reports run
  `--diagnose` (about a minute, do not touch the mouse).
* **Suggestions are slow after a restart:** the next refresh can wait up to 30
  minutes, failed refreshes back off 5, 10, 20 then 30 minutes, and at most 30
  discovery requests are sent an hour. Reset recommendations does not clear that
  request counter.
* **Sleep timer button is missing:** it is hidden when the window is narrower than
  860 points; widen the window.
* **Updates:** a packaged Windows build checks the public GitHub Releases of
  `uintptr64/VYRO` on startup (after the first frame) and from Settings ->
  About. No GitHub token or setup is needed; when a newer release is found the
  app downloads, verifies, stages and installs it and restarts automatically.
  If the check, download or install fails, the error is shown (Settings -> About
  and a toast for an install failure) and the app keeps running. Only a newer
  version is installed and the staging marker is cleared before relaunch, so it
  does not loop. Unpackaged builds say "Updates are not set up for this build."
  and make no update requests. The signed-feed path (`YTMD_UPDATE_FEED_URL` +
  `YTMD_UPDATE_PUBLIC_KEY`) still works; the old Electron app's update feed is refused.
  See `docs/RELEASING.md`.
* **Wayland shortcuts unsupported:** expected; use MPRIS/media keys or the app's
  controls.
* **Windows/macOS:** builds and package definitions are compile-checked only;
  none of the Windows window, tray, media-key, autostart,
  protocol, taskbar-thread, keyboard-layout, lock/unlock, installer, first-start
  copy or packaging paths have been run yet, and YouTube playback has only been
  tested against a local fake server.
