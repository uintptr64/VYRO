# Architecture — native egui app with the native audio engine

Status: current code. There is no web player and no injected page script. The app
draws its own UI and plays music itself. Only the sign-in page is a web view.

## Processes and crates

There is one main process, `ytm-app` (binary `vyro`), plus short-lived
helper threads/processes it starts. On Windows the window is painted with Direct3D 11
through `ytm-host`; the fallback is eframe/OpenGL (Settings > General > Graphics >
Compatibility (OpenGL)). Everything else runs in-process.

| Crate | Role |
| --- | --- |
| `ytm-app` | Binary and wiring: controller, runtime, shell/driver, lifecycle, settings/state, services, discovery host, history reporter, sign-in flow, session vault, updater, crash screen |
| `ytm-ui` | Egui UI: view model, actions, routes, pages (Home with its curated cards, Search, Explore, Library, Album, Artist, Playlist, History, Queue, Lyrics), player bar, miniplayer, settings, dialogs |
| `ytm-core` | UI-neutral models, commands, events, event bus, `PlayerBackend` and integration contracts |
| `ytm-api` | `MusicApi` trait, real InnerTube client (`WEB_REMIX`), offline `DemoApi`, page models, play-history counter and report types |
| `ytm-native-audio` | Native playback engine: stream resolver, sandboxed QuickJS player-script solver, ranged HTTPS streaming, AAC/Opus decoding (Symphonia + rusty-opus), EBU R128 loudness normalization, output (WASAPI/cpal on Windows, paced null sink elsewhere), queue/preload, transitions, Premium route |
| `ytm-recommend` | Pure local recommendation engine (no egui, network or async): trends, taste, co-occurrence, online model, MMR/exploration, exact undo, atomic persistence |
| `ytm-signin` | Google sign-in page inside the main window on Windows (WebView2), with its own short-lived profile |
| `ytm-host` | Window host and Direct3D 11 painter used on Windows |
| `ytm-store`, `ytm-state`, `ytm-log` | Settings (`config.json`), persisted runtime state, redacted logging and panic hook |
| `ytm-os` | Tray, media controls/MPRIS/SMTC, shortcuts, autostart, single instance, deep links |
| `ytm-companion`, `ytm-discord`, `ytm-lyrics`, `ytm-update` | Local companion server, Discord presence, timed lyrics, updater |

## Data flow and threads

* **UI thread:** egui frame loop, `ViewModel` reduction, `UiAction` dispatch, OS layer pump.
  It never blocks on network, disk or audio. It wakes only on input, an arriving `UiEvent`,
  a finished image decode or a real deadline.
* **Controller / task workers:** navigation and API calls, likes/playlists, session checks
  and player commands run on bounded worker threads; answers return as `UiEvent`s.
* **Playback:** `ytm-native-audio` runs a worker thread (queue, resolution, preloads), a
  playback thread per playing track, and short-lived resolver/preload threads.
  The queue and current state are the engine's; integrations observe `Event::PlayerState`.
* **History reporter:** two small background threads (listen counter and report queue),
  fed by player state; nothing runs on the playback path.
* **Discovery:** one discovery worker thread owns the local recommendation engine and
  the automatic queue; candidate requests run on a spawned fetch thread. The UI receives a
  `HomeVm` and the set of songs marked "Not interested".
* **Sleep timer:** one short-lived thread per chosen timer; an older timer is cancelled by
  an id counter. It only sends Pause.
* **Settings/state:** atomic writes; debounced state flush is driven from the event loop,
  not a polling thread.

`EventBus` isolates panicking subscribers. The companion API sees player state and
commands, never the session or cookies.

## Playback and transitions

Public tracks resolve signed out, without cookies, even while signed in. The account is
used only for the user's own uploads, Premium quality when switched on, and history
reporting. If YouTube answers with a bot check, verification demand, account warning or
block, the engine stops and stays stopped (persisted STOP marker) until the user presses
Reset in Settings > Playback; suggestions and history reporting stop too. No PO token,
attestation, DRM or bot-check bypass exists.

Transitions (`playback.transition`: `off`, `gapless`, `smart`, `crossfade`;
`playback.crossfadeSeconds` 1-12):

* `gapless` keeps one output stream open and joins the next track sample-exactly after
  trimming Opus pre-skip/end padding and AAC edit-list/iTunSMPB delay when present.
* `smart` (default) uses gapless inside an album in order; otherwise it looks at the last
  ~12 s of the outgoing tail and first ~5 s of the next head (short-term RMS), skips
  silence, uses the track's own fade-out (about 1.5 s for a hard loud ending), equal-power
  overlap capped by the setting.
* `crossfade` uses a fixed equal-power overlap, still skipping silence and still gapless
  inside an album.
* The next track is preloaded about 30 s before the end (at least 5 s after the track
  starts). If it is not ready, the next starts plainly, never stalling. Only the next
  head is decoded ahead, never a whole song. Curves are equal-power; only if the two
  stretches would together pass full scale, measured before the overlap starts, are
  they pulled towards equal gain (D-053). The track/position/state switch at the overlap midpoint.
  Manual skip/seek/stop/pause cut at once, or use a ~30 ms ramp if an overlap is already
  running. Repeat one joins the track to itself when transitions are not Off.

## Loudness normalization

`playback.loudnessNormalization` (default on) and `playback.loudnessTargetLufs`
(default -14, range -20..=-10) control boost-only normalization in
`ytm-native-audio/src/loudness.rs`. The meter implements ITU-R BS.1770 /
EBU R128 K-weighting for the stream rate, 400 ms blocks with 75% overlap,
-70 LUFS absolute and -10 LU relative gates, and a single partial block for
tracks shorter than 400 ms. Normalization never attenuates or compresses: a
track at or above target gets 0 dB; a quieter track is boosted by
`target - measured`, capped at +24 dB and at the peak headroom keeping boosted
peaks <= ~-0.01 dBFS. Each deck owns a meter and gain ramp; the gain is applied
before mixing (so gapless/crossfade tracks keep their own gains) and before the
speed stretcher (gain independent of speed). `prepare_playback` measures a
bounded prefix (up to 12 s, 250 ms budget) into the playback head and caches
completed short-track measurements; long tracks keep measuring streaming blocks
as they decode ahead, live streams use rolling blocks, and seeks/retries/quality
changes reuse the cached or existing track measurement. The Premium upgrade
keeps the same track gain. The check/long-check paths and both capture/device
sinks receive normalized samples. `LoudnessStatus` is reported to Settings.

## Premium quality

`playback.premiumQuality` (off by default) is only usable signed in and only when Quality
is `Best available`. The Premium route asks for formats 774/141 with the user's session
through the web-music client. Queued next tracks are prepared ahead; a direct click waits
briefly for an in-flight prepare and otherwise starts in normal quality. A song without a
Premium format plays normally and says so; three such songs in a row switch the route off
until restart. A technical failure, refused address or account refusal also turns it off;
a stop signal stops the engine. Uploads always use the account when signed in.

## Play history

Settings > Playback > "Add plays to my YouTube history" (`playback.reportHistory`, default
on). Only while signed in; a real play is reported once after 30 s of listening or half
the track, whichever comes first. Seeking never counts. The background
reporter makes one signed-in `player` request, reads
`playbackTracking.videostatsPlaybackUrl`, checks the HTTPS YouTube host allow-list and
calls it once with a fresh `cpn`. Failures are logged without the URL and never retried
in a loop. A stop answer stops reporting and playback until Reset.

## Recommendations and Home

`ytm-recommend` is local, deterministic and bounded (5,000 candidates, 5 MB file, under
10 MB memory). It keeps at most 30 daily chart snapshots, time-decayed artist/album/source
affinities (about 30-day half-life), item-item co-occurrence (cosine) from related/radio
lists, a small hashed online logistic model with uncertainty bonus, MMR diversity, at
most 2 songs per artist in 10, about 20% exploration, no songs marked "Not interested", an artist
cooldown after two rejections and no song heard in the last 24 h. Undo replays the event
log exactly.

The app stores per-account data under `<user data>/recommendations/<account>/`
(`recommend.json`, `app.json`, `home.json`, `requests.json`). Candidate requests (related, radio,
charts, new releases, home shelves) are polite: at most 12 requests per refresh and 30 in
any rolling hour per PC, persisted across restarts and measured by app uptime. A failed
or low refresh backs off 5, 10, 20 then 30 minutes. Charts and related answers have only
been tested against local fakes, never the real service.

Home shows curated cards, built in `discover/home.rs`:

* **Quick picks** (up to 8): playlists and albums played here at least twice, then those of
  YouTube's Home reply.
* **New releases:** the reply a refresh already fetches, followed and much-played artists
  first.
* **Your genres:** YouTube gives no genre per song, so the most-played artists are matched
  against the playlists of "Moods & genres" categories. This is the only thing that asks
  for something of its own: at most 2 requests a run, one run a day, 10 a week, never
  within 10 minutes of a start, cached 30 days. A genre is named only when two or more
  artists and 15% of the listening match; otherwise the personalised mixes of the Home
  reply are shown under "Made for you". Episodes and Focus plays do not count.
* **Discover** (up to 6 mixes, made daily from the local ranking, each with a reason).

"Not interested" (song menu, a toggle) keeps a song from being suggested or auto-queued.
Set on the playing song it starts the next one at once; Undo clears the mark only.

An empty queue at start is
filled with 20 paused recommendations; fewer than 5 upcoming while playing adds 10.
When the queue reaches its end (last song ended or Next with nothing after it), the
engine emits `PlaybackSignal::EndOfQueue`, discovery adds 10 recommendations and starts
the first one. User-added songs go before automatic ones. Automatic top-up and
end-of-queue filling are off with either recommendation switch, for radio/long lists,
after Clear queue until the user acts, while offline/stopped and while repeat is on.
Radio and long lists request the next page near the end (up to 1000 entries).

## Security and honest limits

Cookies and tokens live in memory and, after a confirmed sign-in, in the OS secret store
(`ytm-app/src/vault.rs`); they are never written to `config.json`, logs, crash reports
or the companion API. The app's own WebView2 profile (`<user data>/signin-profile`,
encrypted by WebView2/Windows) also keeps them until sign-out, so the session can be
renewed: first by Google's cookie renewal request, and where that is refused by loading
YouTube Music once in an unseen, muted view with media blocked
(`ytm-app/src/controller_renew.rs`). Device-bound sessions are not disabled.
Cookies go only to exact HTTPS YouTube hosts; media requests carry no credentials.
`ytm-log` redacts URL paths and secret shapes as a backstop.

Playing with this app is against YouTube's terms, Premium or not; the app shows no ads and
the account or IP can be limited. The builds are unsigned, there is no published release
feed or Rust CI, and **nothing in this build has run on a real Windows PC or with a real
account yet**.
