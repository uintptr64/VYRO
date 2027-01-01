//! Podcast show pages and episode rows.
//!
//! Shapes follow the public parsers (ytmusicapi's podcasts mixin): the header is
//! a `musicResponsiveHeaderRenderer`, each episode a
//! `musicMultiRowListItemRenderer`.

use serde_json::Value;

use super::*;

/// Parses a show page (`MPSP…`). Rows that cannot be read are left out and
/// counted; an empty show is a valid page.
pub(crate) fn parse_podcast(value: &Value, id: &str) -> ParseOutcome<PlaylistPage> {
    let mut parser = Parser::new();
    let header = find_object(value, "musicResponsiveHeaderRenderer")
        .or_else(|| find_object(value, "musicDetailHeaderRenderer"));
    let title = header.and_then(|h| trimmed_nonempty(text_at(h, "title"))).unwrap_or_default();
    let author = header.and_then(|h| trimmed_nonempty(text_at(h, "straplineTextOne")));
    let description = header.and_then(header_description);
    let artwork = header.and_then(|h| find_artwork(h, 512));
    let in_library = header.is_some_and(saved);
    let show = [ArtistRef { id: None, name: title.clone() }];
    let show: &[ArtistRef] = if title.is_empty() { &[] } else { &show };

    let mut sections = secondary_sections(value);
    if sections.is_empty()
        && let Some(list) = find_section_list_in_contents(value)
    {
        sections = list.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
    }
    let (tracks, continuation) =
        collect_track_sections(&sections, &mut parser, artwork.as_ref(), None, show);
    let continuation = continuation.or_else(|| secondary_continuation(value)).map(PageToken::new);
    let playlist_id = id.strip_prefix("MPSP").unwrap_or(id).to_owned();
    let mut podcast = details(&mut parser, String::new()).unwrap_or_default();
    podcast.playlist_id = playlist_id;

    parser.finish(PlaylistPage {
        play_count: None,
        id: id.to_owned(),
        title,
        description,
        author,
        artwork,
        track_count: tracks.len() as u32,
        duration_secs: 0,
        like: LikeState::Unknown,
        in_library,
        editable: false,
        tracks,
        continuation,
        podcast: Some(podcast),
        recommendations: Vec::new(),
    })
}

const UNREADABLE: &str = "unreadableEpisodeRow";

/// The details of the episode rows read so far; `None` when there were none.
pub(super) fn details(parser: &mut Parser, playlist_id: String) -> Option<Box<PodcastDetails>> {
    let skipped = parser.stats.skipped.get(UNREADABLE).copied().unwrap_or(0) as u32;
    let episodes = std::mem::take(&mut parser.episodes);
    (!episodes.is_empty() || skipped > 0)
        .then(|| Box::new(PodcastDetails { playlist_id, episodes, skipped }))
}

/// One episode row, as a playable track plus its details.
pub(super) fn episode(
    row: &Value,
    parser: &mut Parser,
    fallback_artwork: Option<&Artwork>,
    show: &[ArtistRef],
) -> Option<Track> {
    let title = trimmed_nonempty(text_at(row, "title"));
    let (Some(title), Some(video_id)) = (title, video_id(row)) else {
        parser.skip(UNREADABLE);
        return None;
    };
    let progress = row.pointer("/playbackProgress/musicPlaybackProgressRenderer");
    let length = progress
        .and_then(|p| p.get("durationText"))
        .map(text)
        .and_then(|t| trimmed_nonempty(t.trim_matches([' ', '•', '·']).to_owned()));
    let progress_percent = progress
        .and_then(|p| p.get("playbackProgressPercentage"))
        .and_then(Value::as_u64)
        .map(|p| p.min(100) as u8);
    // "12 min left" is what remains, not the length.
    let duration_secs = length.as_deref().filter(|t| !t.ends_with("left")).and_then(length_secs);
    parser.episodes.push(EpisodeInfo {
        video_id: video_id.clone(),
        date: trimmed_nonempty(text_at(row, "subtitle")),
        length,
        description: trimmed_nonempty(text_at(row, "description")),
        progress_percent,
    });
    Some(Track {
        video_id,
        title,
        artists: show.to_vec(),
        album: None,
        duration_secs,
        artwork: find_artwork(row, 240).or_else(|| fallback_artwork.cloned()),
        explicit: explicit_badge(row),
        is_video: false,
        like: like_state_from(row),
        in_library: false,
        // A show is not an editable playlist.
        set_video_id: None,
        // Episodes carry no music play count.
        play_count: None,
    })
}

fn video_id(row: &Value) -> Option<String> {
    ["/onTap/watchEndpoint/videoId", "/playNavigationEndpoint/watchEndpoint/videoId"]
        .iter()
        .find_map(|path| row.pointer(path).and_then(Value::as_str))
        .or_else(|| find_object(row.get("overlay")?, "watchEndpoint")?.get("videoId")?.as_str())
        .or_else(|| {
            // The title links to the episode's page, `MPED` + video id.
            row.pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId")?
                .as_str()?
                .strip_prefix("MPED")
        })
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// "1 hr 25 min", "25 min", "45 sec", or a clock.
fn length_secs(text: &str) -> Option<u32> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let total = words.windows(2).fold(0u32, |total, pair| {
        let unit = match pair[1].trim_end_matches([',', '.']) {
            "hr" | "hrs" | "hour" | "hours" => 3600,
            "min" | "mins" | "minute" | "minutes" => 60,
            "sec" | "secs" | "second" | "seconds" => 1,
            _ => 0,
        };
        total.saturating_add(pair[0].parse::<u32>().unwrap_or(0).saturating_mul(unit))
    });
    if total > 0 { Some(total) } else { parse_clock(text) }
}

fn saved(header: &Value) -> bool {
    let mut toggles = Vec::new();
    find_all_objects(header, "toggleButtonRenderer", &mut toggles);
    toggles.iter().any(|t| t.get("isToggled").and_then(Value::as_bool) == Some(true))
        || header_toggle_saved(header)
}

/// Names of the renderers near the top of a reply, for the log. Names only.
pub(crate) fn page_shape(value: &Value) -> String {
    fn walk(value: &Value, depth: usize, out: &mut Vec<String>) {
        if depth > 8 || out.len() >= 12 {
            return;
        }
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if key.ends_with("Renderer")
                        && key.len() <= 64
                        && key.bytes().all(|b| b.is_ascii_alphabetic())
                        && !out.contains(key)
                    {
                        out.push(key.clone());
                    }
                    walk(child, depth + 1, out);
                }
            }
            Value::Array(items) => items.iter().take(4).for_each(|v| walk(v, depth + 1, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for key in ["contents", "header"] {
        if let Some(part) = value.get(key) {
            walk(part, 0, &mut out);
        }
    }
    if out.is_empty() { "none".to_owned() } else { out.join(",") }
}
