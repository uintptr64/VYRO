# Known issues and honest limits

Written for VYRO 0.8.3, 2027-01-01.

## Not tested on Windows

Automated tests run on Linux, with fake servers, fake sign-in pages and generated audio.
**YouTube playback, Premium, history and discovery have only been tested against a local
fake server, never against YouTube itself.** The Windows code is compile-checked.
**The previous build ran on your Windows PC with your account; the changes in this one
have not. Treat the new and changed parts as untested:** the rename and installer
upgrade from the earlier build, the first-start copy of old data and sign-in, sign-in (WebView2), signed-in library,
likes, playlists, uploaded songs, Premium quality, history reporting, recommendations
and Home cards, song transitions, sleep timer, playing real songs, audio
output and device changes, sleep and wake, tray, media keys and System media controls,
taskbar (its thumbnail buttons and **Song progress on the taskbar button** now run on
their own thread so Explorer cannot freeze the window; never tried on real Windows),
the keyboard-language switch (Win+Space) and lock/unlock (the keyboard-layout freeze
is patched in the bundled window library; never tried on real Windows), global
shortcuts, **Open VYRO at sign-in**, `ytmd://` links, Discord, remote
control apps, High Contrast, reduced motion, display scaling, Direct3D 11 and its
fallback, the fallback fonts for other scripts, smoother scrolling and the
`--diagnose` measurement, and the `--no-taskbar` `--no-media-controls` `--no-tray`
start switches.

## Window, scrolling and diagnose

- **Layout:** page tabs are across the top (Home, Explore, Library, History, Queue), with
  the sidebar toggle, Back/Forward, search, Settings and account on the same bar.
  The sidebar holds only your library: Liked songs and every playlist, with a filter,
  New playlist, play button and tiles/rows view; it can be collapsed or dragged wider.
  Playlists load a page at a time as you scroll and only the rows in view are laid out.
- **Opening albums and playlists:** pages already opened are kept in memory, and
  albums/playlists are also saved per account on disk (`page-*.json`), so reopening
  shows the hero and tracks at once while a quiet background refresh replaces them
  without blanking the list. Resting on a tab, sidebar playlist or card, playing a
  playlist, cards that stay visible on screen for about 0.25 s (only the on-screen
  window, top/left first; fast scrolling does not queue them), and the warm-up after
  start prefetch likely first pages with a bounded queue (2 at a time, 12 waiting),
  deduplicated with a click on the same page.
  Prefetch stops while offline for a short backoff and stops on a bot check or rate
  limit; account changes and sign-out cancel it and drop other accounts' copies.
  Measured only with the fake delayed API (400 ms latency: cold click about 400 ms,
  hover/visible-prefetched or second click 0 ms in the fake test, under 50 ms bound);
  real YouTube network timing is unverified.
- **Scrolling:** frames are paced by the display's vertical sync, texture uploads are
  capped per pass, and tooltips are only evaluated for the widget under the pointer and
  not while scrolling. Frame pacing, texture and tooltip changes are compile-checked and
  unit-tested only; how smooth it feels on real Windows hardware has not been measured
  here.
- **`--diagnose`:** `vyro.exe --diagnose` (the cargo build output is also
  `vyro.exe`) measures the running app for about a
  minute, then quits. It scrolls Home and the library by itself, so do not touch the
  mouse or keyboard while it runs. It writes numbers only to
  `ytm-diagnose-report.txt` beside the exe, or in `%APPDATA%\VYRO` when the
  exe's folder is read-only. Its numbers on real Windows hardware have not been collected
  yet.
- **Start switches:** `--no-taskbar`, `--no-media-controls` and `--no-tray` leave one
  part of the Windows integration out, to find what a fault comes from. A part that is
  off is never installed. The first line of the log
  names what is on.
- **Start-up loading and sign-in:** the loading screen shows real steps and lets the app
  through as soon as the sign-in is confirmed and Home is ready, after 5 seconds at the
  latest; the check then finishes behind it. While it runs, your name, picture and
  Premium state are the remembered ones, and likes and playlist changes are refused.
  Offline or on a server error the stored sign-in is kept and tried again; only a clear
  "not signed in" answer asks you to sign in. Timing was measured with a local fake
  service only, never with YouTube or on Windows.
- **Pages you already opened** are not swapped while you look at them: a changed answer
  shows the next time you open the page (or with Refresh). After a change you made
  yourself it shows as it arrives.

## What this build does not do

- **No web player, Classic view or custom CSS.** The app has its own player. The only
  web page it shows is Google's sign-in page, inside the app window, while you sign in.
- **Public songs and your account.** When you are signed in and Premium quality is on
  (the default), every song is requested with your account. With it off, public songs
  are requested signed out. Items that need an account or membership can only play
  through the account route; if YouTube offers no usable format the app says so.
- **Premium quality** (Settings > Playback > Audio quality > "Premium quality (up to
  about 256 kbps)") is **on by default** and only usable while signed in. An older
  settings file whose Premium switch was never touched is turned on once; a switch the
  user turned off stays off. Switching it on after turning it off asks for confirmation
  ("Turn on"). It also only applies when Quality is set to **Best available**; the status
  line says so otherwise. "Now playing:" in Audio quality shows the real format (for
  example `Opus · 141 kbps · 48 kHz`).
  - With Premium on and an account signed in, **every song is asked for with the account
    and plays from that Premium stream only**; the signed-out stream is not asked, not
    even after a refusal or failure. While the song is being fetched the player bar
    shows "Preparing Premium..." after about 0.7 seconds of buffering.
  - When the stream cannot be had, playback pauses with a plain message and does not
    retry in a loop: a refused media address ("The rest of this song couldn't be loaded.
    Press play to try again.") gets one fresh address and one waited try; a rate limit
    says "YouTube asked to slow down. Wait a moment, then press play."; an account still
    being checked says "Still checking your account. Press play to try again."; a changed
    player says "YouTube changed its player, so Premium songs can't play until the app is
    updated."; a failed script download says "Couldn't reach YouTube. Press play to try
    again." A bot check, account warning or block stops the engine as before.
  - An account that was never offered a Premium format and gets none for **three songs in
    a row** switches Premium off until the app restarts and the status line says so.
  - The player-script preparation can take about 15 seconds once after a YouTube player
    update. All of this has only been tested against a local fake server, with generated
    audio (Opus), never against real YouTube Premium streams, AAC (itag 141) or Windows.
- **Uploaded songs play while signed in** using your account; signed out they cannot.
- **Listening history** is reported only while signed in and only with Settings >
  Playback > "Add plays to my YouTube history" on (the default). A real play is reported
  once after 30 seconds of listening or half the song, whichever comes first; seeking
  never counts. Signing out or switching accounts drops a pending report.
  Each report makes its own signed-in player request and calls the tracking URL once
  with a fresh `cpn`; a failure is logged without the URL and is not retried in a loop.
  A bot check, account warning or block stops reporting and playback, writes the STOP
  marker and stays stopped until you press Reset in Settings > Playback. This has only
  been tested against a local fake server, not a real YouTube account.
- **Recommendations and the Home page.** Home shows Quick picks, New releases, Your
  genres and Discover mixes. Genres are a guess from the artists you play, matched against
  the playlists of YouTube's genre pages; they take weeks to fill in, and until a genre is
  clear you see YouTube's own mixes under "Made for you". Mood categories are skipped by
  their English names. Album plays count towards Quick picks only for albums played here.
  Learning stays on this PC in
  `%APPDATA%\VYRO\recommendations\<account>\` and is never sent anywhere.
  **At most 30 discovery requests are sent in any hour**, counted for this PC and kept
  across restarts; a damaged counter file blocks requests for an hour. "Reset
  recommendations" deletes the learned data but does not clear this request counter.
  **Suggestions can take time after a restart:** the next refresh normally waits up to
  30 minutes, and failed or low refreshes wait 5, 10, 20 then 30 minutes; being offline
  sends nothing. **Chart and related answers have only been tested against local fake
  servers and have never been checked against the real YouTube service.**
  - "Not interested" in a song's menu keeps it from being suggested or queued for you.
    Chosen on the song that is playing, it also starts the next one (or stops if there is
    none); Undo clears the mark but does not go back. A paused song is only marked.
  - Right-click a Home card or shelf to hide it ("Hide card" / "Hide shelf"); hidden
    choices are saved with the recommendations data and cleared by "Reset
    recommendations". This has only been tested on local fake data.
  - Learning also uses what was really heard: full plays and repeats count more, early
    skips count against a song and rest it for a while, later-day returns to an artist
    can show "You keep coming back to ...", and a listened-then-skipped song can return
    later. Like the rest of the recommendations this is tested only on local fake data.
  - The queue fills with 20 recommendations, selected and paused, when it is empty at
    start; it never starts sound by itself. With fewer than 5 songs left while playing
    (and no radio continuation) it adds 10. User-added songs go before automatic ones.
    When the last song ends (or Next is pressed with nothing after it) 10
    recommendations are added and the first one starts, so playback continues; this is
    off while repeat is on, for radio/long lists, when offline or stopped, or when either
    recommendation switch is off. After Clear queue the song keeps playing and new
    recommendations follow when it ends.
- **Song transitions** (Settings > Playback > Song transitions) are Off, Gapless, Smart
  (default) or Crossfade, with a 1-12 second Longest fade / Fade length slider. The next
  track is prepared about 30 seconds before the current one ends (at least 5 seconds
  after it starts); if it is not ready, the next song starts on its own with a short gap.
  An "album" is a queue of one album in order, not shuffled. Gapless trims what the file
  states (Opus pre-skip and end padding, AAC edit list or iTunSMPB); an AAC file that
  states neither keeps a few hundredths of a second of silence. Smart skips silence at
  both ends, uses the song's own fade-out, and gives a hard loud ending a fade of about
  1.5 seconds. Crossfade has a fixed length and still skips silence. Inside an album in
  order all three joining modes are gapless. Repeat one is gapless only when transitions
  are not Off; in Off mode it restarts with a gap. Skip, stop and pause cut at once, or
  fade out in about 30 ms if an overlap is already running. The next track's decoder and
  first seconds are prepared before the overlap; no whole song is decoded into memory.
- **Bass and surround audio:** Opus streams decode from the authoritative
  OpusHead channel count, mapping family (including multistream surround),
  pre-skip and Q7.8 output gain; surround is downmixed to stereo keeping LFE
  and front channels; the resolver prefers the plain stereo duplicate over
  DRC/spatial variants; mono devices use a phase-safe downmix so out-of-phase
  bass is not cancelled; and the resampler has low-frequency tests. Tested on
  Linux with generated audio and a synthetic 60 Hz fixture only, never on real
  Windows, real YouTube streams or real speakers.
- **Loudness normalization** (Settings > Playback > Loudness normalization, on by
  default, target -14 LUFS, adjustable -14 to -8): boost-only, one constant gain
  per track, capped so the true peak stays at or below -1 dBTP. Limits:
  - A boost needs the whole track's peak. A track longer than about 12 s plays
    unchanged the first time and is boosted from its next play; measurements are
    kept in memory only (64 tracks), so restarting the app forgets them. Live
    streams are never boosted.
  - Most released music peaks at or above -1 dBTP, so it gets no boost at any
    target. Quiet songs with high peaks stay below the target.
  - Nothing in the app limits or compresses. The third-party Opus decoder
    (rusty-opus 1.2.2) does clip its output at full scale, in 0.8.2 as well;
    decision open for 0.8.4. A hot source or a speed other than 1x can still
    exceed -1 dBTP.
  - Windows shared mode has its own limiter, which raw streams cannot bypass
    either. Microsoft does not document its threshold, so that it stays inactive
    at -1 dBTP is expected but unproven. Driver and endpoint effects also apply.
    A raw output stream could become an opt-in setting; it would also switch off
    the user's own equaliser and headphone effects.
  - Tested with generated audio on Linux only.
- **Playback speed:** 0.5x to 2x from the player-bar speed button (shown when the
  window is at least 720 points wide) or Settings > Playback. The speed is saved across
  restarts and applies to a playing song at once, preserving pitch with a time-stretch;
  position, seeking, transitions and track end stay in media time. Tested with generated
  audio and fake servers, not yet on Windows.
- **The queue can still end.** Radio and long lists now ask for another page near the
  end (one request at a time, up to 1000 entries), but they end if YouTube returns no
  more or you are offline. A failed page request is tried again at the next track, not
  in a loop.
- **Sleep timer:** moon button in the player bar (shown when the window is at least 860
  points wide). Choices are Off, 15, 30, 45 or 60 minutes; it pauses at the end, shows a
  toast and never starts music. It is not saved across a restart.
- **Audio only.** Videos play their sound. Live streams play through their HLS playlist (unencrypted AAC/Opus segments) with no seeking or duration; offline or unsupported live streams show a clear message. Live stations reworked, not confirmed with a real station.
- Missing: "save to library" button on a song, whole-app zoom, speaker fill, casting.
- **Emoji are drawn without colour.**
- Right-to-left text is reordered for display; the search box cursor is not
  right-to-left aware.
- The volume slider is hidden when the window is narrower than 720 points; the sleep
  timer button is hidden when it is narrower than 860 points.
- **Company accounts with their own sign-in provider cannot sign in.** The sign-in view
  shows only Google and YouTube pages.

## Risks

- Playing with the app's own player is **against YouTube's terms**, Premium or not. It
  shows no ads, can get the account or IP address limited, and can stop working
  whenever YouTube changes. This build has no first-play dialog: pressing Play starts
  the song straight away.
- Premium and history use your real YouTube account through an unofficial client, and
  YouTube can limit the account. On a bot check, verification demand or account warning,
  playback, suggestions and history reporting stop and stay stopped until you press
  Reset. The app does not try to get around any of them.
- The builds are **unsigned**; SmartScreen and antivirus warnings are expected. There
  is no Rust CI. Packaged Windows builds update automatically from the public GitHub
  Releases of `uintptr64/VYRO` with no token and no setup: a newer release is
  downloaded and verified in the background and installed when the app closes, or with
  Restart now. The release
  helper `scripts/github-release.py` and an optional Ed25519 manifest key are documented
  in `docs/RELEASING.md`. The GitHub provider and the Windows post-exit update helper
  have only been tested against local fake servers on Linux, never against the real
  public GitHub API or a real Windows PC.
- Signing in needs Microsoft's WebView2 Runtime (normally present on Windows 10/11).

## Graphics

Direct3D 11 is the default on Windows. Settings > General > **Graphics mode**, from the
next start: **Automatic** (now the same as Composition), **Composition**
(DirectComposition), **Classic** (the swap chain on the window) or **OpenGL**. If
composition cannot be created, or the device is lost twice within ten minutes, the
app goes on with Classic and logs it. If Direct3D fails to start, the next start uses
OpenGL by itself and says so. A start with `--present=window` overrides the setting.

- Composition has not been run on Windows. A window that stays black without an error
  is not detected: start once with `--present=window`, then choose Classic.
- A window hidden behind another one is still drawn, playing bars included: Windows
  does not report it, and guessing from other windows can freeze a visible one. A
  window on another virtual desktop stops the bars.
- Whether a locked screen or a display that is off still stops drawing in composition
  has not been checked.
- Playing bars: the D3D11 host animates visible bars smoothly (~60 fps) without running
  the UI by redrawing only their small damage rects and reusing cached static GPU
  geometry. The OpenGL fallback repaints the UI at ~30 fps. Hidden, paused or reduced
  motion still stops them.
- A minimised window keeps its swap chain (about 16 MB at 1080p, 29 MB at 1440p, full
  screen), so that restoring it shows the picture at once.

## Remote control by other apps

Off by default (**Remote control by other apps** in Settings > Integrations). It
listens on this computer only (`127.0.0.1:9863`)
and is not announced on the network, so phones and other PCs cannot control the app.
Traffic is plain HTTP on the loopback address. **Let web pages reach it** is on by
default (CORS wildcard); **Accept a new app** controls the 4-digit approval window and
**Apps with access** lists authorized apps.

## Logs

On Windows the log is `%APPDATA%\VYRO\logs\main.log` (override with
`YTMD_LOG_DIR`). It is owner-only, redacts URL paths and secret-shaped values, and its
first line names which start switches are on. Settings > About > Copy build info and
`Collect-Logs.cmd` are the safe things to send; do not send `config.json` or
`secrets.json`.

## Smaller security items

- Unix only: the companion socket is briefly created with default permissions before
  being restricted to the owner. The Windows pipe is restricted to your user.
- Update release notes are not signature-checked; the release archive/manifest
  integrity is checked (Ed25519 when a key is configured, otherwise GitHub's
  SHA-256 digest or SHA256SUMS plus size). Updates need no GitHub token or
  credential at all; the legacy token secret is removed on open and never sent.
  A local attacker with access to the user's filesystem is out of scope.
- A second launch can block if the running app stops reading its pipe.

## Restart

If a restart (update or settings change) stalls, the app exits after the time limit but
does not reopen by itself. Start it again by hand.

## Licence

GPL-3.0-only, like the original. If the app is ever distributed, ship the source or a
written offer, `LICENSE` and `THIRD-PARTY-NOTICES.txt`.

## Going back to the old Electron app

Quit VYRO from the tray, then uninstall **VYRO** in Windows Settings > Apps.
Choose **No** when asked about deleting data if you want to keep logs and settings.
The old Electron app and its `%APPDATA%\YouTube Music Desktop App` folder are never
touched; just start it again. The old `%APPDATA%\Magpi` folder from the previous
app and the older `%APPDATA%\ytmdesktop-rs` folder are kept as backups and are left
alone by VYRO's uninstaller.
