//! One live signed-out test, ignored by default.
//!
//! Run by hand with:
//! `cargo test -p ytm-api --test live -- --ignored --nocapture`
//!
//! It never signs in and never touches playback. It exercises the real
//! YouTube Music web API for the signed-out reads that were verified against
//! the service: home, search, album, artist, playlist, queue and lyrics link.
//! Signed-in reads and every write are deliberately absent here; they need a
//! real account and have not been tested against the real service.

use std::time::Instant;

use ytm_api::client::InnerTubeClient;
use ytm_api::testing::block_on;
use ytm_api::{Cancellation, MusicApi, SearchFilter};

#[test]
#[ignore = "hits the live music.youtube.com API signed out; run once by hand"]
fn live_signed_out_reads() {
    let client = InnerTubeClient::new(None);
    let cancel = Cancellation::new();
    assert!(!client.has_session(), "the live test must stay signed out");

    let started = Instant::now();
    let home = block_on(client.home(None, &cancel)).expect("live home");
    let home_ms = started.elapsed().as_secs_f64() * 1000.0;
    let home_items: usize = home.shelves.iter().map(|shelf| shelf.items.len()).sum();
    println!(
        "live home: {} shelves, {} items, continuation={} ({home_ms:.0} ms)",
        home.shelves.len(),
        home_items,
        home.continuation.is_some()
    );
    assert!(!home.shelves.is_empty(), "home returned no shelves");

    let started = Instant::now();
    let search = block_on(client.search("mariah carey", SearchFilter::All, None, &cancel))
        .expect("live search");
    let search_ms = started.elapsed().as_secs_f64() * 1000.0;
    let search_items: usize = search.shelves.iter().map(|shelf| shelf.items.len()).sum();
    println!(
        "live search: {} shelves, {} items ({search_ms:.0} ms)",
        search.shelves.len(),
        search_items
    );
    assert!(!search.shelves.is_empty(), "search returned no shelves");

    let video_id = search
        .shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .find_map(|item| item.playable_video_id().map(str::to_owned))
        .unwrap_or_else(|| "fRyhqobl0sk".to_owned());
    let playlist_id = home
        .shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .find_map(|item| item.playlist_id.clone())
        .unwrap_or_else(|| "RDCLAK5uy_nDL8KeBrUagwyISwNmyEiSfYgz1gVCesg".to_owned());

    let started = Instant::now();
    let album_search = block_on(client.search(
        "mariah carey merry christmas",
        SearchFilter::Albums,
        None,
        &cancel,
    ))
    .expect("live album search");
    let album_search_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!("live album search: {} shelves ({album_search_ms:.0} ms)", album_search.shelves.len());
    let album_id = album_search
        .shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .find(|item| item.kind == ytm_api::ItemKind::Album)
        .and_then(|item| item.browse_id.clone())
        .unwrap_or_else(|| "MPREb_JCxqCCAndci".to_owned());
    let started = Instant::now();
    let album = block_on(client.album(&album_id, &cancel)).expect("live album");
    let album_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "live album: {} by {} ({} tracks, {} parsed, {album_ms:.0} ms)",
        album.title,
        album.artists.first().map(|a| a.name.as_str()).unwrap_or("?"),
        album.track_count,
        album.tracks.len()
    );
    assert!(!album.tracks.is_empty(), "album returned no tracks");

    let artist_id = album
        .artists
        .iter()
        .find_map(|artist| artist.id.clone())
        .unwrap_or_else(|| "UCKRnq8aBOCanYlffje7HyvA".to_owned());
    let started = Instant::now();
    let artist = block_on(client.artist(&artist_id, &cancel)).expect("live artist");
    let artist_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "live artist: {} (top={} albums={} singles={} related={}, {artist_ms:.0} ms)",
        artist.name,
        artist.top_tracks.len(),
        artist.albums.len(),
        artist.singles.len(),
        artist.related.len()
    );
    assert!(!artist.top_tracks.is_empty() || !artist.albums.is_empty(), "artist returned nothing");

    let started = Instant::now();
    let playlist = block_on(client.playlist(&playlist_id, None, &cancel)).expect("live playlist");
    let playlist_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "live playlist: {} ({} tracks, {} parsed, {playlist_ms:.0} ms)",
        playlist.title,
        playlist.track_count,
        playlist.tracks.len()
    );
    assert!(!playlist.tracks.is_empty(), "playlist returned no tracks");

    let started = Instant::now();
    let queue = block_on(client.queue(Some(&video_id), None, None, &cancel)).expect("live queue");
    let queue_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "live queue: current={} up_next={} continuation={} ({queue_ms:.0} ms)",
        queue.current.as_ref().map(|track| track.title.as_str()).unwrap_or("none"),
        queue.up_next.len(),
        queue.continuation.is_some()
    );
    assert!(queue.current.is_some(), "queue returned no current track");
    assert!(
        !queue.up_next.is_empty(),
        "single-video queue returned no up-next entries; the radio mix was not followed"
    );

    let started = Instant::now();
    let lyrics = block_on(client.lyrics_link(&video_id, &cancel)).expect("live lyrics link");
    let lyrics_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "live lyrics link: video={} link={} ({lyrics_ms:.0} ms)",
        video_id,
        lyrics.as_ref().map(|link| link.browse_id.as_str()).unwrap_or("none")
    );
    assert!(lyrics.is_some(), "lyrics link returned none for a known track");
    assert_eq!(client.skipped_renderer_count(), 0, "live responses had unknown renderers");
}

// ---------------------------------------------------------------------------
// Live parser audit (ignored): fetch the raw signed-out InnerTube pages and
// compare the parser's result with the renderers actually present.
// ---------------------------------------------------------------------------

fn audit_field(html: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\":\"");
    let start = html.find(&needle)? + needle.len();
    let bytes = html.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => {
                let raw = &html[start..index];
                return serde_json::from_str::<String>(&format!("\"{raw}\"")).ok();
            }
            _ => index += 1,
        }
    }
    None
}

fn audit_walk<'a>(value: &'a serde_json::Value, key: &str, out: &mut Vec<&'a serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(found) = map.get(key) {
                out.push(found);
            }
            for child in map.values() {
                audit_walk(child, key, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                audit_walk(item, key, out);
            }
        }
        _ => {}
    }
}

fn audit_text(value: &serde_json::Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(text) = value.get("simpleText").and_then(|v| v.as_str()) {
        return text.to_owned();
    }
    value
        .get("runs")
        .and_then(|v| v.as_array())
        .map(|runs| {
            runs.iter()
                .filter_map(|run| run.get("text").and_then(|v| v.as_str()))
                .collect::<String>()
        })
        .unwrap_or_default()
}

struct LiveAudit {
    agent: ureq::Agent,
    key: String,
    version: String,
    visitor: String,
}

impl LiveAudit {
    fn new() -> Self {
        #[allow(deprecated)]
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
            )
            .timeout_global(Some(std::time::Duration::from_secs(30)))
            .build()
            .into();
        let html = agent
            .get("https://music.youtube.com/")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Cookie", "SOCS=CAISAiAD")
            .call()
            .expect("shell")
            .body_mut()
            .read_to_string()
            .expect("shell body");
        let key = audit_field(&html, "INNERTUBE_API_KEY").expect("api key");
        let version = audit_field(&html, "INNERTUBE_CLIENT_VERSION").expect("client version");
        let visitor = audit_field(&html, "VISITOR_DATA").unwrap_or_default();
        Self { agent, key, version, visitor }
    }

    fn post(&self, endpoint: &str, mut body: serde_json::Value) -> serde_json::Value {
        body["context"] = serde_json::json!({
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": self.version,
                "hl": "en",
                "gl": "US",
                "visitorData": self.visitor,
            }
        });
        let response = self
            .agent
            .post(&format!(
                "https://music.youtube.com/youtubei/v1/{endpoint}?key={}&prettyPrint=false",
                self.key
            ))
            .header("Content-Type", "application/json")
            .header("Origin", "https://music.youtube.com")
            .header("X-Origin", "https://music.youtube.com")
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", &self.version)
            .header("Cookie", "SOCS=CAISAiAD")
            .send(serde_json::to_vec(&body).expect("json body"))
            .expect("live post");
        let text = response.into_body().read_to_string().expect("live body");
        serde_json::from_str(&text).expect("live json")
    }
}

#[test]
#[ignore = "hits the live music.youtube.com API signed out; run once by hand"]
fn live_signed_out_parser_audit() {
    let raw = LiveAudit::new();
    let client = InnerTubeClient::new(None);
    let cancel = Cancellation::new();

    // Home
    let raw_home = raw.post("browse", serde_json::json!({"browseId": "FEmusic_home"}));
    let mut shelves = Vec::new();
    for key in ["musicCarouselShelfRenderer", "musicShelfRenderer", "gridRenderer"] {
        audit_walk(&raw_home, key, &mut shelves);
    }
    let mut responsive = Vec::new();
    audit_walk(&raw_home, "musicResponsiveListItemRenderer", &mut responsive);
    let mut two_row = Vec::new();
    audit_walk(&raw_home, "musicTwoRowItemRenderer", &mut two_row);
    let home = block_on(client.home(None, &cancel)).expect("live home");
    let parsed_items: usize = home.shelves.iter().map(|s| s.items.len()).sum();
    println!(
        "AUDIT home raw_shelves={} parsed_shelves={} raw_items={} parsed_items={}",
        shelves.len(),
        home.shelves.len(),
        responsive.len() + two_row.len(),
        parsed_items
    );
    for shelf in &home.shelves {
        println!("  parsed shelf {:?} items={}", shelf.title, shelf.items.len());
    }

    // Search
    let raw_search =
        raw.post("search", serde_json::json!({"query": "mariah carey all i want for christmas"}));
    let mut s_resp = Vec::new();
    audit_walk(&raw_search, "musicResponsiveListItemRenderer", &mut s_resp);
    let mut s_two = Vec::new();
    audit_walk(&raw_search, "musicTwoRowItemRenderer", &mut s_two);
    let search = block_on(client.search(
        "mariah carey all i want for christmas",
        SearchFilter::All,
        None,
        &cancel,
    ))
    .expect("live search");
    let search_items: usize = search.shelves.iter().map(|s| s.items.len()).sum();
    println!(
        "AUDIT search raw_items={} parsed_items={} shelves={}",
        s_resp.len() + s_two.len(),
        search_items,
        search.shelves.len()
    );

    // Album
    let album_id = "MPREb_JCxqCCAndci";
    let raw_album = raw.post("browse", serde_json::json!({"browseId": album_id}));
    let mut a_rows = Vec::new();
    audit_walk(&raw_album, "musicResponsiveListItemRenderer", &mut a_rows);
    let mut a_headers = Vec::new();
    audit_walk(&raw_album, "musicResponsiveHeaderRenderer", &mut a_headers);
    let album = block_on(client.album(album_id, &cancel)).expect("live album");
    println!(
        "AUDIT album raw_rows={} parsed_tracks={} title={:?} artists={:?} year={:?} track_count={} duration={} like={:?}",
        a_rows.len(),
        album.tracks.len(),
        album.title,
        album.artists.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
        album.year,
        album.track_count,
        album.duration_secs,
        album.like
    );
    if let Some(header) = a_headers.first() {
        let mut like_buttons = Vec::new();
        audit_walk(header, "likeButtonRenderer", &mut like_buttons);
        println!(
            "  raw header subtitle={:?} second={:?} like_statuses={:?}",
            audit_text(header.get("subtitle").unwrap_or(&serde_json::Value::Null)),
            audit_text(header.get("secondSubtitle").unwrap_or(&serde_json::Value::Null)),
            like_buttons
                .iter()
                .filter_map(|b| b.get("likeStatus").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
        );
    }
    for (i, track) in album.tracks.iter().enumerate().take(3) {
        println!(
            "  track {i}: title={:?} artists={:?} duration={:?} explicit={} video={}",
            track.title,
            track.artists.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
            track.duration_secs,
            track.explicit,
            track.is_video
        );
    }

    // Playlist (use the first playlist the live home advertises)
    let playlist_id = home
        .shelves
        .iter()
        .flat_map(|shelf| &shelf.items)
        .find_map(|item| item.playlist_id.clone())
        .unwrap_or_else(|| "RDCLAK5uy_nc1rJer0ujwb18gK4ainV9G7CjnBgn_G4".to_owned());
    let raw_playlist = raw.post(
        "browse",
        serde_json::json!({"browseId": format!("VL{}", playlist_id.trim_start_matches("VL"))}),
    );
    let mut p_rows = Vec::new();
    audit_walk(&raw_playlist, "musicResponsiveListItemRenderer", &mut p_rows);
    let mut p_headers = Vec::new();
    audit_walk(&raw_playlist, "musicResponsiveHeaderRenderer", &mut p_headers);
    let playlist = block_on(client.playlist(&playlist_id, None, &cancel)).expect("live playlist");
    println!(
        "AUDIT playlist id={} raw_rows={} parsed_tracks={} title={:?} track_count={} duration={} author={:?} continuation={}",
        playlist_id,
        p_rows.len(),
        playlist.tracks.len(),
        playlist.title,
        playlist.track_count,
        playlist.duration_secs,
        playlist.author,
        playlist.continuation.is_some()
    );
    if let Some(header) = p_headers.first() {
        println!(
            "  raw header title={:?} subtitle={:?} second={:?}",
            audit_text(header.get("title").unwrap_or(&serde_json::Value::Null)),
            audit_text(header.get("subtitle").unwrap_or(&serde_json::Value::Null)),
            audit_text(header.get("secondSubtitle").unwrap_or(&serde_json::Value::Null))
        );
    }
    for (i, track) in playlist.tracks.iter().enumerate().take(3) {
        println!(
            "  track {i}: title={:?} artists={:?} album={:?} duration={:?} explicit={} like={:?}",
            track.title,
            track.artists.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
            track.album.as_ref().map(|a| a.title.clone()),
            track.duration_secs,
            track.explicit,
            track.like
        );
    }

    // Artist
    let artist_id = "UCKRnq8aBOCanYlffje7HyvA";
    let raw_artist = raw.post("browse", serde_json::json!({"browseId": artist_id}));
    let mut ar_shelves = Vec::new();
    audit_walk(&raw_artist, "musicShelfRenderer", &mut ar_shelves);
    let mut ar_carousels = Vec::new();
    audit_walk(&raw_artist, "musicCarouselShelfRenderer", &mut ar_carousels);
    let artist = block_on(client.artist(artist_id, &cancel)).expect("live artist");
    println!(
        "AUDIT artist name={:?} raw_shelves={} raw_carousels={} parsed top={} albums={} singles={} related={} continuation={}",
        artist.name,
        ar_shelves.len(),
        ar_carousels.len(),
        artist.top_tracks.len(),
        artist.albums.len(),
        artist.singles.len(),
        artist.related.len(),
        artist.continuation.is_some()
    );
    for (i, shelf) in ar_carousels.iter().enumerate() {
        let title = shelf
            .pointer("/header/musicCarouselShelfBasicHeaderRenderer/title")
            .map(audit_text)
            .unwrap_or_default();
        let contents =
            shelf.get("contents").and_then(|v| v.as_array()).map(|v| v.len()).unwrap_or(0);
        println!("  raw carousel {i}: title={title:?} items={contents}");
    }
    if let Some(shelf) = ar_shelves.first() {
        let contents =
            shelf.get("contents").and_then(|v| v.as_array()).map(|v| v.len()).unwrap_or(0);
        println!("  raw shelf title={:?} contents={contents}", shelf.get("title").map(audit_text));
    }

    // Queue
    let video_id = "fRyhqobl0sk";
    let raw_queue = raw.post(
        "next",
        serde_json::json!({
            "videoId": video_id,
            "isAudioOnly": true,
            "enablePersistentPlaylistPanel": true,
            "watchEndpointMusicSupportedConfigs": {
                "watchEndpointMusicConfig": {
                    "hasPersistentPlaylistPanel": true,
                    "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                }
            }
        }),
    );
    let mut q_panels = Vec::new();
    audit_walk(&raw_queue, "playlistPanelVideoRenderer", &mut q_panels);
    let mut q_auto = Vec::new();
    audit_walk(&raw_queue, "automixPreviewVideoRenderer", &mut q_auto);
    let queue = block_on(client.queue(Some(video_id), None, None, &cancel)).expect("live queue");
    println!(
        "AUDIT queue raw_panels={} automix={} current={:?} up_next={} continuation={}",
        q_panels.len(),
        q_auto.len(),
        queue.current.as_ref().map(|t| t.title.clone()),
        queue.up_next.len(),
        queue.continuation.is_some()
    );
}
