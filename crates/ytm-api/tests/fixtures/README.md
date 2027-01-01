# ytm-api test fixtures

## `live/` — recorded signed-out responses

Recorded on 2026-12-24 from `https://music.youtube.com/youtubei/v1/*` as the
`WEB_REMIX` web client with no account, no cookies and no sign-in. They are the
real response shapes, trimmed to the renderers the page models need, then
scrubbed before committing:

* `responseContext` replaced with a minimal `logged_in=0` marker;
* `visitorData` / `VISITOR_DATA` values replaced with `SCRUBBED_VISITOR_DATA`;
* continuation tokens replaced with `SCRUBBED_CONTINUATION`;
* `responseId`, `clickTrackingParams`, `trackingParams`, `loggingContext` and
  `serializedContextData` removed.

Public content ids (video, album, artist, playlist ids) and public thumbnail
URLs remain because they are the data being parsed. No cookie, session token or
account identifier is present.

* `home.json` — `browse {browseId: "FEmusic_home"}`
* `search.json` — `search {query: "mariah carey all i want for christmas"}`
* `album.json` — `browse {browseId: "MPREb_JCxqCCAndci"}`
* `artist.json` — `browse {browseId: "UCKRnq8aBOCanYlffje7HyvA"}` (trimmed
  shelves: Top songs, Albums, Singles & EPs, Fans might also like)
* `playlist.json` — `browse {browseId: "VLRDCLAK5uy_nDL8KeBrUagwyISwNmyEiSfYgz1gVCesg"}`
* `queue.json` — `next {videoId: "fRyhqobl0sk", …}` (also contains the lyrics
  tab `MPLYt_JCxqCCAndci-2` used for the lyrics-link parser). Its Up-next panel
  holds only the selected track and the `automixPreviewVideoRenderer` naming
  the radio playlist `RDAMVMfRyhqobl0sk`; the parser must not count the preview
  as an unknown renderer.
* `queue_radio.json` — `next {videoId: "fRyhqobl0sk", playlistId: "RDAMVMfRyhqobl0sk"}`
  (trimmed to the selected track plus 5 up-next tracks; the continuation token
  is scrubbed to `SCRUBBED_RADIO_CONTINUATION`). This is the separate radio
  request the page issues; the client follows the advertised playlist id.
* `home.json.gz` — gzip copy of the scrubbed `home.json` for the compression test

## `synthetic/` — clearly synthetic signed-in/write shapes

These are **not** recordings. They are hand-built fixtures labelled synthetic
to exercise shapes that cannot be captured without signing in: the account
menu, library and history reads, continuation responses, and the write
endpoints (like, playlist create/edit, feedback/subscription). Signed-in reads
and every write remain untested against the real service until a real account
runs them.

The candidate-gathering reads are also synthetic because the live response
shapes could not be checked while writing them:

* `charts.json` — **SYNTHETIC** `browse {browseId: "FEmusic_charts"}` with two
  song chart shelves (ranks 1–3 and 4–5) plus a non-song artists shelf that
  must be filtered out.
* `next_related.json` — **SYNTHETIC** `next {videoId: "synth_seed_video"}`
  whose tabs include a `Related` tab (`MPTRsynth_related_tab`,
  `MUSIC_PAGE_TYPE_TRACK_RELATED`).
* `related.json` — **SYNTHETIC** `browse {browseId: "MPTRsynth_related_tab"}`
  with related song rows, a duplicate, the seed track, and a non-song card
  that must be ignored.
