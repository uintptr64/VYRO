# ytm-native-audio

Native audio engine behind `ytm_core::PlayerBackend`; the app's only playback
engine. This crate has no download/save feature and never runs a web page for
playback.

## What is implemented

| Part | Where | Notes |
| --- | --- | --- |
| Stream resolution | `src/resolver.rs` | Single seam for YouTube changes: client table (`VISIONOS`, `IOS_PRODUCER` signed out; `TVHTML5` downgraded, `WEB_REMIX` signed in), format selection, typed error classification. |
| Session | `src/session.rs` | Uses `ytm_api::Session` in memory. Cookies + `SAPISIDHASH` only for exact HTTPS YouTube hosts (`music.youtube.com`, `www.youtube.com`, `accounts.youtube.com`); media (`*.googlevideo.com`) never gets credentials; never logged/persisted. |
| Ranged streaming | `src/http.rs`, `src/source.rs` | A reader thread fetches bounded `Range` requests (at most 1 MiB) at network speed and asks for the next one while about half a minute is left, so no response stays open while audio plays; a silent read is dropped after 3.5 s and resumed at the right offset. |
| Live HLS | `src/hls.rs` | Master/media m3u8 parsing, live playlist refresh, fMP4 init+segments, MPEG-TS to AAC ADTS extraction, clear unsupported error for encrypted HLS; live streams have no seeking or duration. |
| Decode | `src/decode.rs` | Symphonia 0.5.5 (MP4/AAC-LC, WebM demux) + `rusty-opus` 1.2.2 (Opus); output stereo 48 kHz f32. |
| Output | `src/sink.rs` | Paced null sink on Linux headless hosts; WASAPI via cpal 0.18 on Windows (`Default`) fed by an atomic lock-free ring (no allocation/locks in the audio callback). No file output. |
| PlayerBackend | `src/backend.rs`, `src/engine.rs` | play, pause, seek, volume/mute, next/previous, queue add/remove/move/index, shuffle, repeat, position, end of track, preload one next track, typed errors. |
| Player script and solver | `src/script.rs`, `vendor/yt-dlp-ejs` | Version from `iframe_api`/music page, disk cache by version, vendored yt-dlp-ejs in QuickJS (768 MiB memory, 16 MiB stack, 90 s limits, no host I/O APIs), `signatureTimestamp` for the signed-in clients; script fetched only from exact HTTPS YouTube hosts without cookies. |
| Robustness | `src/source.rs`, `src/engine.rs` | Bounded reconnect on dropped media connections, one expiry refresh on 403/410 then fallback, 429 stop/backoff, one prepared (pre-opened decoder; sink opened at the switch) next track for gapless switch, suspend/resume, sink recreation on output-device loss, 48 kHz↔device conversion and cubic volume ratio (`playback.ratioVolume`). |
| API queue | `src/engine.rs` | On Navigate, fills the queue from `MusicApi::queue` (current + up-next/automix/radio, up to two pages/50 entries) when an API is supplied by the app. |
| Fallback | `src/fallback.rs` | Typed reason + track id + position; duplicate suppression; hard stop only after a bot check, account warning or block; a short back-off only after repeated network/server errors. |
| Diagnostic | `src/check.rs` | `--native-check [video id]`: every stage once, 15 s of audio, redacted report. |

## Limits (firm)

* The client order is fixed; another client is tried only after an ordinary
  technical failure, never after protection, a bot check, an account answer or an
  age, region or paid restriction. A start delay in the response is waited out.
* No DRM circumvention; DRM/paid formats beyond the session's entitlement are
  skipped and reported (`DrmProtected` / `Entitlement`). Signed-out mode never
  selects Premium itags (774/141).
* No attestation/PO token generation, forging or replay.
* No bot-check, CAPTCHA, age or region workaround; each becomes a typed failure
  and only a bot check, warning or block stops the engine.
* Signed out by default. Signed-in uses only the in-memory `ytm_api::Session`
  supplied by the app (`AccountMode::Session` setting); tests use fakes and
  synthetic sessions.
* Politeness: one resolution at a time, minimum gap between metadata requests,
  one preloaded track, a short back-off after repeated server errors, and an automatic
  stop with a clear message on any block/account warning, then hand-off to the
  web player.
* No download/save feature: there is no WAV/file output and no decoded audio is
  written to disk. The probe plays to a paced null sink and prints JSON metrics.

## Player script sandbox

Formats with `signatureCipher` or a non-empty `n` query parameter are solved by
`script.rs` with the vendored yt-dlp-ejs solver (`vendor/yt-dlp-ejs/NOTICE.md`).
The player script is fetched only from exact HTTPS YouTube hosts without cookies,
cached on disk by version (24 MiB cap) and run in QuickJS with no host I/O APIs
and memory, stack and time limits. Output is charset- and length-checked and the
media URL is re-validated against the HTTPS YouTube host allow-list.
Attestation/PO-token demands are typed errors, never generated or replayed.

## Diagnostic

`vyro.exe --native-check [video id]` writes
`native-check-<time>.txt` in the log folder. See `src/check.rs`.

## Test binary

```
ytm-native-audio-probe resolve <video_id> [--api-base URL] [--allow-loopback]
ytm-native-audio-probe play-url --url URL --mime MIME --seconds N
ytm-native-audio-probe play <video_id> --seconds N   (signed-out only)
ytm-native-audio-probe check-list FILE [--seconds N]
ytm-native-audio-probe serve-file FILE --port PORT
ytm-native-audio-probe first-try [video_id] [--seconds N] [--ask-more]
```

The probe accepts no credentials: the signed-in first try is the app's
**Test this engine** button.

## Windows checks still needed

Not runnable on a headless Linux build host (no sound device, no Windows machine):

1. `Default` output opens WASAPI through cpal on a real device and is audible
   (the Linux measurements use the paced null sink).
2. Device sample format/rate conversion (48 kHz stereo -> device default) and
   pause/seek latency through the cpal ring buffer.
3. Signed-in `AccountMode::Session` with a real Premium session through the
   app's **Test this engine** button (first real try): which of `TVHTML5`
   downgraded / `WEB_REMIX` returns plain audio URLs, whether 774/141 are
   offered and selected, and whether any format needs the player script (then it
   must fall back, not solve).
4. Network/IP-dependent signed-out resolution (this IP got a bot check on the
   first live request) and the 20-track list.
5. `ytm-app` wiring in the real app process on a Windows machine.
