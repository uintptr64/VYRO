//! Live HLS (m3u8) playback: playlist parsing, segment fetching and MPEG-TS
//! audio extraction for the native engine.
//!
//! A live YouTube stream is usually offered as an HLS master playlist whose
//! media playlist lists short media segments. [`HlsSource`] turns those
//! segments into one continuous, non-seekable byte stream for
//! [`crate::decode::StreamDecoder`]:
//!
//! * fMP4 segments (with an `#EXT-X-MAP` init segment) are passed through as
//!   init + media fragments; Symphonia's MP4 reader consumes them sequentially.
//! * MPEG-TS segments are reduced to their AAC ADTS elementary stream, which
//!   Symphonia's ADTS reader consumes.
//! * A live media playlist without `#EXT-X-ENDLIST` is reloaded on its own
//!   clock; already-fetched segments are skipped by media sequence number.
//!   Segments are fetched ahead, so playback sits behind the live edge.
//!
//! Only plain (unencrypted) HLS is supported. An `#EXT-X-KEY` other than
//! `METHOD=NONE` is a typed unsupported error, never silently ignored.

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use symphonia::core::io::MediaSource;

use crate::error::NativeAudioError;
use crate::http::{Http, HttpError, with_cancel_token};
use crate::source::RangeStats;

/// Largest HLS playlist accepted (bytes).
const MAX_PLAYLIST_BYTES: usize = 8 * 1024 * 1024;
/// Largest HLS media/init segment accepted (bytes).
const MAX_SEGMENT_BYTES: usize = 32 * 1024 * 1024;
/// How much of the emitted stream is kept for container header inspection.
const HEAD_BYTES: usize = 64 * 1024;
/// How long a live playlist may stay unchanged before the stream is declared
/// stalled (also bounded by six target durations).
const STALE_PLAYLIST_LIMIT: Duration = Duration::from_secs(45);
/// Segments before the end of a live playlist where playback joins it.
const LIVE_EDGE_SEGMENTS: usize = 3;
/// Live segments in a row that may be missing before the stream fails.
const MAX_MISSING_SEGMENTS: u32 = 3;
/// Audio fetched ahead of the decoder before fetching pauses. A paused player
/// reaches this and then sends nothing.
const AHEAD_LIMIT_S: f64 = 30.0;
/// Waiting this long for audio means the output (about 2 s) has run dry.
const STALL: Duration = Duration::from_millis(1500);
/// What is collected after running dry before playing on.
const REFILL_S: f64 = 10.0;

#[derive(Debug, Clone, PartialEq, Eq)]
enum HlsError {
    Unsupported(String),
    Malformed(String),
}

impl HlsError {
    fn into_native(self) -> NativeAudioError {
        match self {
            Self::Unsupported(detail) => NativeAudioError::Unsupported { detail },
            Self::Malformed(detail) => {
                NativeAudioError::Decode { detail: format!("HLS: {detail}") }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct AudioRendition {
    uri: Option<String>,
    group_id: Option<String>,
    default: bool,
    autoselect: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Variant {
    uri: String,
    bandwidth: Option<u64>,
    codecs: Vec<String>,
    audio_group: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct MasterPlaylist {
    variants: Vec<Variant>,
    audio: Vec<AudioRendition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ByteRange {
    length: u64,
    offset: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct MediaSegment {
    sequence: u64,
    uri: String,
    duration: f64,
    discontinuity: bool,
    byte_range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq)]
struct MediaPlaylist {
    target_duration: f64,
    media_sequence: u64,
    end_list: bool,
    map: Option<String>,
    segments: Vec<MediaSegment>,
}

fn parse_attributes(line: &str) -> Vec<(String, String)> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in line.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                current.push(ch);
            }
            ',' if !quoted => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
        .into_iter()
        .filter_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            let value = value.trim();
            let value =
                value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(value);
            Some((key.trim().to_ascii_uppercase(), value.to_owned()))
        })
        .collect()
}

/// Resolves `reference` against `base`, for the absolute and relative forms HLS
/// playlists use. Query and fragment on the base are dropped.
fn resolve_url(base: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return None;
    }
    if reference.starts_with("https://") || reference.starts_with("http://") {
        return Some(reference.to_owned());
    }
    let scheme_end = base.find("://")?;
    let scheme = &base[..scheme_end];
    let after_scheme = &base[scheme_end + 3..];
    let authority_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let path_and_rest = &after_scheme[authority_end..];
    let path = path_and_rest.split(['?', '#']).next().unwrap_or("");
    if let Some(rest) = reference.strip_prefix("//") {
        return Some(format!("{scheme}://{rest}"));
    }
    if reference.starts_with('/') {
        return Some(format!("{scheme}://{authority}{reference}"));
    }
    if reference.starts_with('?') {
        return Some(format!("{scheme}://{authority}{path}{reference}"));
    }
    let directory = path.rsplit_once('/').map_or("/", |(dir, _)| {
        if dir.is_empty() {
            "/"
        } else {
            // Keep the slash: `format!("{directory}/")` below.
            dir
        }
    });
    let joined = if directory == "/" {
        format!("{scheme}://{authority}/{reference}")
    } else {
        format!("{scheme}://{authority}{directory}/{reference}")
    };
    Some(joined)
}

fn parse_master_playlist(text: &str, base: &str) -> Result<MasterPlaylist, HlsError> {
    let mut playlist = MasterPlaylist::default();
    let mut pending: Option<(Option<u64>, Vec<String>, Option<String>)> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attributes(attrs);
            let get = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
            if get("TYPE").is_some_and(|value| value.eq_ignore_ascii_case("AUDIO")) {
                let uri = get("URI").and_then(|uri| resolve_url(base, uri));
                playlist.audio.push(AudioRendition {
                    uri,
                    group_id: get("GROUP-ID").map(str::to_owned),
                    default: get("DEFAULT").is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                    autoselect: get("AUTOSELECT").is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                });
            }
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = parse_attributes(attrs);
            let get = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
            let bandwidth = get("BANDWIDTH").and_then(|value| value.parse::<u64>().ok());
            let codecs = get("CODECS")
                .map(|value| {
                    value
                        .split(',')
                        .map(|codec| codec.trim().to_ascii_lowercase())
                        .filter(|codec| !codec.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let audio_group = get("AUDIO").map(str::to_owned);
            pending = Some((bandwidth, codecs, audio_group));
        } else if line.starts_with('#') {
            continue;
        } else if let Some((bandwidth, codecs, audio_group)) = pending.take() {
            if let Some(uri) = resolve_url(base, line) {
                playlist.variants.push(Variant { uri, bandwidth, codecs, audio_group });
            }
        }
    }
    if playlist.variants.is_empty() && playlist.audio.iter().all(|audio| audio.uri.is_none()) {
        return Err(HlsError::Malformed("master playlist has no media playlist".to_owned()));
    }
    Ok(playlist)
}

fn is_audio_codec(codec: &str) -> bool {
    codec.contains("mp4a")
        || codec.contains("aac")
        || codec.contains("opus")
        || codec.contains("vorbis")
        || codec.contains("ac-3")
        || codec.contains("ec-3")
        || codec.contains("flac")
}

fn is_video_codec(codec: &str) -> bool {
    codec.contains("avc1")
        || codec.contains("avc3")
        || codec.contains("hvc1")
        || codec.contains("hev1")
        || codec.contains("vp8")
        || codec.contains("vp9")
        || codec.contains("av01")
        || codec.contains("dvh")
}

/// Chooses the audio media playlist from a master playlist: a separate audio
/// rendition first, else the best variant carrying audio (audio-only preferred,
/// otherwise the lowest bandwidth so no more video than needed is fetched).
fn select_master_url(base: &str, text: &str) -> Result<String, HlsError> {
    let master = parse_master_playlist(text, base)?;
    let mut best_audio: Option<(u8, &AudioRendition)> = None;
    for audio in &master.audio {
        let Some(uri) = audio.uri.as_deref() else { continue };
        let score = u8::from(audio.default) * 2 + u8::from(audio.autoselect);
        if best_audio.is_none_or(|(best, _)| score > best) {
            best_audio = Some((score, audio));
        }
        let _ = uri;
    }
    if let Some((_, audio)) = best_audio
        && let Some(uri) = audio.uri.as_deref()
        && let Some(resolved) = resolve_url(base, uri)
    {
        return Ok(resolved);
    }
    let has_audio = |variant: &Variant| variant.codecs.iter().any(|codec| is_audio_codec(codec));
    let has_video = |variant: &Variant| variant.codecs.iter().any(|codec| is_video_codec(codec));
    let audio_only: Vec<&Variant> =
        master.variants.iter().filter(|v| has_audio(v) && !has_video(v)).collect();
    if let Some(best) = audio_only.iter().max_by_key(|variant| variant.bandwidth.unwrap_or(0)) {
        return Ok(best.uri.clone());
    }
    let with_audio: Vec<&Variant> =
        master.variants.iter().filter(|variant| has_audio(variant)).collect();
    // AAC-LC before HE-AAC: the decoder reads only the low half of HE-AAC.
    if let Some(smallest) = with_audio.iter().min_by_key(|variant| {
        let low_complexity = variant.codecs.iter().any(|codec| codec == "mp4a.40.2");
        (!low_complexity, variant.bandwidth.unwrap_or(u64::MAX))
    }) {
        return Ok(smallest.uri.clone());
    }
    master
        .variants
        .iter()
        .min_by_key(|variant| variant.bandwidth.unwrap_or(u64::MAX))
        .map(|variant| variant.uri.clone())
        .ok_or_else(|| HlsError::Malformed("master playlist has no variant".to_owned()))
}

fn parse_byte_range(value: &str) -> Result<ByteRange, HlsError> {
    let value = value.trim();
    let (length, offset) = match value.split_once('@') {
        Some((length, offset)) => (length, Some(offset)),
        None => (value, None),
    };
    let length = length
        .trim()
        .parse::<u64>()
        .map_err(|_| HlsError::Malformed("invalid EXT-X-BYTERANGE length".to_owned()))?;
    if length == 0 {
        return Err(HlsError::Malformed("empty EXT-X-BYTERANGE".to_owned()));
    }
    let offset = match offset {
        Some(offset) => Some(
            offset
                .trim()
                .parse::<u64>()
                .map_err(|_| HlsError::Malformed("invalid EXT-X-BYTERANGE offset".to_owned()))?,
        ),
        None => None,
    };
    Ok(ByteRange { length, offset })
}

fn parse_media_playlist(text: &str, base: &str) -> Result<MediaPlaylist, HlsError> {
    let mut target_duration = 0.0f64;
    let mut media_sequence = 0u64;
    let mut end_list = false;
    let mut map: Option<String> = None;
    let mut segments: Vec<MediaSegment> = Vec::new();
    let mut pending_duration: Option<f64> = None;
    let mut pending_discontinuity = false;
    let mut pending_byte_range: Option<ByteRange> = None;
    let mut last_range_end: Option<(String, u64)> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = value.trim().parse::<f64>().unwrap_or(0.0).max(0.0);
        } else if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value.trim().parse::<u64>().unwrap_or(0);
        } else if line.starts_with("#EXT-X-ENDLIST") {
            end_list = true;
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attributes(attrs);
            let get = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
            if get("BYTERANGE").is_some() {
                return Err(HlsError::Unsupported(
                    "byte-range EXT-X-MAP init segments are not supported".to_owned(),
                ));
            }
            let uri = get("URI")
                .and_then(|uri| resolve_url(base, uri))
                .ok_or_else(|| HlsError::Malformed("EXT-X-MAP without URI".to_owned()))?;
            map = Some(uri);
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attributes(attrs);
            let method = attrs
                .iter()
                .find(|(key, _)| key == "METHOD")
                .map(|(_, value)| value.as_str())
                .unwrap_or("NONE");
            if !method.eq_ignore_ascii_case("NONE") {
                return Err(HlsError::Unsupported(format!(
                    "HLS encryption ({method}) is not supported"
                )));
            }
        } else if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byte_range = Some(parse_byte_range(value)?);
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            let duration =
                value.split(',').next().unwrap_or("").trim().parse::<f64>().unwrap_or(0.0);
            pending_duration = Some(duration.max(0.0));
        } else if line.starts_with("#EXT-X-DISCONTINUITY") {
            pending_discontinuity = true;
        } else if line.starts_with('#') {
            continue;
        } else {
            let duration = pending_duration
                .take()
                .ok_or_else(|| HlsError::Malformed("media segment without EXTINF".to_owned()))?;
            let uri = resolve_url(base, line)
                .ok_or_else(|| HlsError::Malformed("invalid media segment URI".to_owned()))?;
            let byte_range = match pending_byte_range.take() {
                Some(mut range) => {
                    if range.offset.is_none() {
                        let next = last_range_end
                            .as_ref()
                            .filter(|(last_uri, _)| last_uri == &uri)
                            .map(|(_, end)| *end)
                            .unwrap_or(0);
                        range.offset = Some(next);
                    }
                    let start = range.offset.unwrap_or(0);
                    last_range_end = Some((uri.clone(), start.saturating_add(range.length)));
                    Some(range)
                }
                None => None,
            };
            let sequence = media_sequence.saturating_add(segments.len() as u64);
            segments.push(MediaSegment {
                sequence,
                uri,
                duration,
                discontinuity: std::mem::take(&mut pending_discontinuity),
                byte_range,
            });
        }
    }
    if segments.is_empty() && !end_list && map.is_none() {
        // An empty live playlist is allowed (the source will reload it), but a
        // file with neither segments nor live tags is not a playlist.
        if !text.contains("#EXT-X-TARGETDURATION") && !text.contains("#EXT-X-MEDIA-SEQUENCE") {
            return Err(HlsError::Malformed("not an HLS media playlist".to_owned()));
        }
    }
    Ok(MediaPlaylist { target_duration, media_sequence, end_list, map, segments })
}

fn is_master_playlist(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim();
        line.starts_with("#EXT-X-STREAM-INF:")
            || line.starts_with("#EXT-X-MEDIA:")
            || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
    }) && !text.lines().any(|line| line.trim().starts_with("#EXTINF:"))
}

fn looks_like_ts(data: &[u8]) -> bool {
    data.len() >= 188 && data[0] == 0x47 && (data.len() < 376 || data[188] == 0x47)
}

fn psi_section(payload: &[u8], pusi: bool) -> Option<&[u8]> {
    if pusi {
        let pointer = *payload.first()? as usize;
        payload.get(1 + pointer..)
    } else {
        Some(payload)
    }
}

fn parse_pat(payload: &[u8], pusi: bool, pmt_pid: &mut Option<u16>) {
    let Some(section) = psi_section(payload, pusi) else { return };
    if section.len() < 12 || section[0] != 0x00 {
        return;
    }
    let section_length = ((usize::from(section[1]) & 0x0f) << 8) | usize::from(section[2]);
    let end = (3 + section_length).min(section.len());
    let body_end = end.saturating_sub(4);
    let mut at = 8;
    while at + 4 <= body_end {
        let program = u16::from_be_bytes([section[at], section[at + 1]]);
        let pid = ((u16::from(section[at + 2]) & 0x1f) << 8) | u16::from(section[at + 3]);
        if program != 0 {
            *pmt_pid = Some(pid);
            return;
        }
        at += 4;
    }
}

fn parse_pmt(
    payload: &[u8],
    pusi: bool,
    audio_pid: &mut Option<u16>,
    unsupported: &mut Option<u8>,
) {
    let Some(section) = psi_section(payload, pusi) else { return };
    if section.len() < 12 || section[0] != 0x02 {
        return;
    }
    let section_length = ((usize::from(section[1]) & 0x0f) << 8) | usize::from(section[2]);
    let end = (3 + section_length).min(section.len());
    let body_end = end.saturating_sub(4);
    let program_info_length = ((usize::from(section[10]) & 0x0f) << 8) | usize::from(section[11]);
    let mut at = 12 + program_info_length;
    while at + 5 <= body_end {
        let stream_type = section[at];
        let pid = ((u16::from(section[at + 1]) & 0x1f) << 8) | u16::from(section[at + 2]);
        let info_length =
            ((usize::from(section[at + 3]) & 0x0f) << 8) | usize::from(section[at + 4]);
        if stream_type == 0x0f {
            *audio_pid = Some(pid);
            return;
        }
        if matches!(stream_type, 0x11 | 0x03 | 0x04) {
            unsupported.get_or_insert(stream_type);
        }
        at += 5 + info_length;
    }
}

fn append_pes(out: &mut Vec<u8>, payload: &[u8], remaining: &mut Option<usize>) {
    match remaining {
        Some(0) => {}
        Some(left) => {
            let take = payload.len().min(*left);
            out.extend_from_slice(&payload[..take]);
            *left -= take;
        }
        None => out.extend_from_slice(payload),
    }
}

/// Packed-audio segments start with an ID3 tag that carries only a timestamp.
fn strip_id3(mut data: Vec<u8>) -> Vec<u8> {
    while data.len() >= 10 && data.starts_with(b"ID3") {
        let size =
            data[6..10].iter().fold(0usize, |size, byte| size << 7 | usize::from(byte & 0x7f));
        let footer = if data[5] & 0x10 != 0 { 10 } else { 0 };
        let end = (10 + size + footer).min(data.len());
        data.drain(..end);
    }
    data
}

/// Extracts the AAC ADTS elementary stream from one MPEG-TS HLS segment.
fn demux_ts_audio(data: &[u8]) -> Result<Vec<u8>, HlsError> {
    let mut pmt_pid = None;
    let mut audio_pid = None;
    let mut unsupported = None;
    let mut out = Vec::new();
    let mut in_pes = false;
    let mut pes_remaining: Option<usize> = None;
    let mut packets = 0usize;
    for packet in data.chunks_exact(188) {
        if packet[0] != 0x47 {
            continue;
        }
        packets += 1;
        let pusi = packet[1] & 0x40 != 0;
        let pid = ((u16::from(packet[1]) & 0x1f) << 8) | u16::from(packet[2]);
        let afc = (packet[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue;
        }
        let mut offset = 4usize;
        if afc == 3 {
            let length = usize::from(packet[4]);
            offset = 5 + length;
            if offset >= 188 {
                continue;
            }
        }
        let payload = &packet[offset..];
        if payload.is_empty() {
            continue;
        }
        if pid == 0 {
            parse_pat(payload, pusi, &mut pmt_pid);
        } else if Some(pid) == pmt_pid {
            parse_pmt(payload, pusi, &mut audio_pid, &mut unsupported);
        } else if Some(pid) == audio_pid {
            if pusi {
                if payload.len() < 9 || payload[..3] != [0, 0, 1] {
                    in_pes = false;
                    pes_remaining = None;
                    continue;
                }
                let pes_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
                let header_len = 9 + usize::from(payload[8]);
                if header_len > payload.len() {
                    // A PES header split across TS packets: drop this packet;
                    // the next PUSI starts a fresh PES packet.
                    in_pes = false;
                    pes_remaining = None;
                    continue;
                }
                in_pes = true;
                pes_remaining = if pes_len > 0 {
                    Some(pes_len.saturating_sub(header_len.saturating_sub(6)))
                } else {
                    None
                };
                append_pes(&mut out, &payload[header_len..], &mut pes_remaining);
            } else if in_pes {
                append_pes(&mut out, payload, &mut pes_remaining);
            }
        }
    }
    if packets == 0 {
        return Err(HlsError::Malformed("segment is not an MPEG-TS stream".to_owned()));
    }
    if audio_pid.is_none() {
        if unsupported == Some(0x11) {
            return Err(HlsError::Unsupported(
                "HLS MPEG-TS LATM AAC audio is not supported".to_owned(),
            ));
        }
        return Err(HlsError::Malformed("MPEG-TS HLS segment has no AAC audio stream".to_owned()));
    }
    if out.is_empty() {
        return Err(HlsError::Malformed("MPEG-TS HLS segment carried no audio".to_owned()));
    }
    Ok(out)
}

fn map_http_error(error: HttpError, stage: &str) -> NativeAudioError {
    match error {
        HttpError::Network(detail) => NativeAudioError::StreamNetwork { detail },
        HttpError::Status { status, retry_after, .. } => NativeAudioError::StreamRejected {
            status,
            retry_after,
            detail: format!("HLS {stage} returned HTTP {status}"),
        },
    }
}

/// Fetched audio waiting for the decoder.
#[derive(Default)]
struct Queue {
    /// Bytes and seconds of audio (0 for an init segment).
    chunks: VecDeque<(Vec<u8>, f64)>,
    seconds: f64,
    /// The playlist's target duration, once known.
    target: f64,
    /// Nothing more will come: the end, or why fetching stopped.
    ended: Option<Option<NativeAudioError>>,
}

#[derive(Default)]
struct Ahead {
    queue: Mutex<Queue>,
    changed: Condvar,
    closed: AtomicBool,
}

impl Ahead {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn wait<'a>(
        &self,
        queue: std::sync::MutexGuard<'a, Queue>,
    ) -> std::sync::MutexGuard<'a, Queue> {
        // Short, so that a stop is seen without anyone signalling.
        match self.changed.wait_timeout(queue, Duration::from_millis(20)) {
            Ok((queue, _)) => queue,
            Err(poisoned) => poisoned.into_inner().0,
        }
    }
}

/// HLS media source feeding a continuous non-seekable byte stream to Symphonia.
/// A thread of its own follows the playlist and fetches ahead of the decoder.
pub(crate) struct HlsSource {
    ahead: Arc<Ahead>,
    fetcher: Option<Fetcher>,
    stop: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<NativeAudioError>>>,
    head: Arc<Mutex<Vec<u8>>>,
    buffer: Vec<u8>,
    offset: usize,
    /// Audio has reached the decoder, so running dry is an underrun.
    started: bool,
}

/// The network side of [`HlsSource`].
struct Fetcher {
    http: Http,
    manifest_url: String,
    user_agent: String,
    stop: Arc<AtomicBool>,
    allow_loopback: bool,
    stats: Arc<Mutex<RangeStats>>,
    media_url: Option<String>,
    playlist: Option<MediaPlaylist>,
    next_segment: usize,
    last_sequence: Option<u64>,
    emitted_map: Option<String>,
    stale_since: Option<Instant>,
    missing: u32,
    container_logged: bool,
    /// When the playlist was last asked for, and whether it had news.
    loaded: Instant,
    grew: bool,
    /// Duration of the chunk [`Fetcher::next_chunk`] returned last.
    chunk_seconds: f64,
    fetch_ms: u128,
}

impl HlsSource {
    /// Creates an HLS source and the failure/stats handles the decoder shares.
    pub(crate) fn new(
        http: Http,
        manifest_url: String,
        user_agent: String,
        stop: Arc<AtomicBool>,
        allow_loopback: bool,
    ) -> (Self, Arc<Mutex<Option<NativeAudioError>>>, Arc<Mutex<RangeStats>>) {
        let failure = Arc::new(Mutex::new(None));
        let stats = Arc::new(Mutex::new(RangeStats::default()));
        (
            Self {
                ahead: Arc::default(),
                stop: Arc::clone(&stop),
                failure: Arc::clone(&failure),
                head: Arc::default(),
                buffer: Vec::new(),
                offset: 0,
                started: false,
                fetcher: Some(Fetcher {
                    http,
                    manifest_url,
                    user_agent,
                    stop,
                    allow_loopback,
                    stats: Arc::clone(&stats),
                    media_url: None,
                    playlist: None,
                    next_segment: 0,
                    last_sequence: None,
                    emitted_map: None,
                    stale_since: None,
                    missing: 0,
                    container_logged: false,
                    loaded: Instant::now(),
                    grew: true,
                    chunk_seconds: 0.0,
                    fetch_ms: 0,
                }),
            },
            failure,
            stats,
        )
    }

    /// The first bytes of the emitted stream, as far as they have been read.
    pub(crate) fn head(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.head)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The next fetched chunk, waiting for it. `None` at the end.
    fn take_chunk(&mut self) -> Result<Option<Vec<u8>>, NativeAudioError> {
        if let Some(fetcher) = self.fetcher.take() {
            let ahead = Arc::clone(&self.ahead);
            std::thread::Builder::new()
                .name("ytm-native-hls".to_owned())
                .spawn(move || fetcher.run(&ahead))
                .map_err(|_| NativeAudioError::Decode {
                    detail: "HLS: could not start fetching".to_owned(),
                })?;
        }
        let asked = Instant::now();
        let mut stalled = false;
        let mut queue = self.ahead.lock();
        loop {
            if self.stopped() {
                return Err(NativeAudioError::Cancelled);
            }
            let ended = queue.ended.is_some();
            // After running dry: collect a cushion first, but never wait for
            // one forever.
            let enough = !stalled
                || ended
                || queue.seconds >= REFILL_S
                || asked.elapsed().as_secs_f64() > queue.target * 3.0;
            // A refusal is reported at once; other ends after what is queued.
            let refused = matches!(
                queue.ended,
                Some(Some(NativeAudioError::StreamRejected { status: 401 | 403 | 429, .. }))
            );
            if enough
                && !refused
                && let Some((bytes, seconds)) = queue.chunks.pop_front()
            {
                queue.seconds = (queue.seconds - seconds).max(0.0);
                if stalled {
                    crate::trace::stage(format_args!(
                        "stage=hls underrun waited_ms={} buffered_s={:.1}",
                        asked.elapsed().as_millis(),
                        queue.seconds + seconds
                    ));
                }
                self.ahead.changed.notify_all();
                return Ok(Some(bytes));
            }
            if let Some(end) = &queue.ended
                && (refused || queue.chunks.is_empty())
            {
                return end.clone().map_or(Ok(None), Err);
            }
            stalled |= self.started && asked.elapsed() >= STALL;
            queue = self.ahead.wait(queue);
        }
    }
}

impl Fetcher {
    /// Follows the playlist until it ends, fails or nobody is listening.
    fn run(mut self, ahead: &Ahead) {
        let closed = || ahead.closed.load(Ordering::Relaxed);
        loop {
            let mut queue = ahead.lock();
            while queue.seconds >= AHEAD_LIMIT_S && !closed() && !self.stopped() {
                queue = ahead.wait(queue);
            }
            drop(queue);
            if closed() || self.stopped() {
                return;
            }
            let next = self.next_chunk();
            let mut queue = ahead.lock();
            queue.target = self.playlist.as_ref().map_or(0.0, |playlist| playlist.target_duration);
            let done = match next {
                Ok(Some(bytes)) => {
                    queue.seconds += self.chunk_seconds;
                    queue.chunks.push_back((bytes, self.chunk_seconds));
                    false
                }
                Ok(None) => {
                    queue.ended = Some(None);
                    true
                }
                Err(error) => {
                    if !matches!(error, NativeAudioError::Cancelled) {
                        self.log_failure(&error);
                    }
                    queue.ended = Some(Some(error));
                    true
                }
            };
            let buffered = queue.seconds;
            drop(queue);
            ahead.changed.notify_all();
            if !done && self.chunk_seconds > 0.0 {
                crate::trace::stage(format_args!(
                    "stage=segment seq={} dur_s={:.1} fetch_ms={} buffered_s={buffered:.1}",
                    self.last_sequence.unwrap_or(0),
                    self.chunk_seconds,
                    self.fetch_ms
                ));
            }
            if done {
                return;
            }
        }
    }

    fn count(&self, change: impl FnOnce(&mut RangeStats)) {
        change(&mut self.stats.lock().unwrap_or_else(|p| p.into_inner()));
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn check_url(&self, url: &str) -> Result<(), NativeAudioError> {
        crate::resolver::validate_media_url(url, self.allow_loopback)
            .map_err(NativeAudioError::Resolution)
    }

    fn fetch_bytes(
        &self,
        url: &str,
        max_bytes: usize,
        stage: &str,
    ) -> Result<Vec<u8>, NativeAudioError> {
        if self.stopped() {
            return Err(NativeAudioError::Cancelled);
        }
        self.check_url(url)?;
        let http = self.http.clone();
        let url_owned = url.to_owned();
        let user_agent = self.user_agent.clone();
        let stop = Arc::clone(&self.stop);
        let again = || !stop.load(Ordering::Relaxed);
        let result = with_cancel_token(Some(Arc::clone(&self.stop)), || {
            http.get_media_bytes(&url_owned, max_bytes, &user_agent, &again)
        });
        self.count(|stats| stats.requests += 1);
        match result {
            Ok(bytes) => {
                self.count(|stats| stats.bytes_fetched += bytes.len() as u64);
                Ok(bytes)
            }
            Err(error) => {
                if self.stopped() {
                    Err(NativeAudioError::Cancelled)
                } else {
                    Err(map_http_error(error, stage))
                }
            }
        }
    }

    fn fetch_range_bytes(
        &self,
        url: &str,
        range: ByteRange,
        stage: &str,
    ) -> Result<Vec<u8>, NativeAudioError> {
        if self.stopped() {
            return Err(NativeAudioError::Cancelled);
        }
        self.check_url(url)?;
        let start = range.offset.unwrap_or(0);
        let last = start.saturating_add(range.length - 1);
        let http = self.http.clone();
        let url_owned = url.to_owned();
        let user_agent = self.user_agent.clone();
        let stop = Arc::clone(&self.stop);
        let again = || !stop.load(Ordering::Relaxed);
        let result = with_cancel_token(Some(Arc::clone(&self.stop)), || {
            http.get_range(&url_owned, start, last, &user_agent, &again)
        });
        self.count(|stats| stats.requests += 1);
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                if self.stopped() {
                    return Err(NativeAudioError::Cancelled);
                }
                return Err(map_http_error(error, stage));
            }
        };
        let mut bytes = Vec::new();
        let mut piece = [0u8; 16 * 1024];
        loop {
            match response.reader.read(&mut piece) {
                Ok(0) => break,
                Ok(read) => {
                    bytes.extend_from_slice(&piece[..read]);
                    if bytes.len() as u64 >= range.length {
                        bytes.truncate(range.length as usize);
                        break;
                    }
                }
                Err(err) => {
                    return Err(NativeAudioError::StreamNetwork {
                        detail: format!("HLS {stage} read error: {}", err.kind()),
                    });
                }
            }
        }
        if bytes.len() as u64 != range.length {
            return Err(NativeAudioError::StreamNetwork {
                detail: format!("HLS {stage} ended early"),
            });
        }
        self.count(|stats| stats.bytes_fetched += bytes.len() as u64);
        Ok(bytes)
    }

    fn fetch_playlist_text(&self, url: &str, stage: &str) -> Result<String, NativeAudioError> {
        let bytes = self.fetch_bytes(url, MAX_PLAYLIST_BYTES, stage)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn fetch_segment(
        &self,
        playlist: &MediaPlaylist,
        segment: &MediaSegment,
    ) -> Result<Vec<u8>, NativeAudioError> {
        let raw = match segment.byte_range {
            Some(range) => self.fetch_range_bytes(&segment.uri, range, "segment")?,
            None => self.fetch_bytes(&segment.uri, MAX_SEGMENT_BYTES, "segment")?,
        };
        if playlist.map.is_some() {
            Ok(raw)
        } else if looks_like_ts(&raw) {
            demux_ts_audio(&raw).map_err(HlsError::into_native)
        } else {
            Ok(strip_id3(raw))
        }
    }

    fn wait(&self, duration: Duration) -> Result<(), NativeAudioError> {
        let until = Instant::now() + duration;
        while Instant::now() < until {
            if self.stopped() {
                return Err(NativeAudioError::Cancelled);
            }
            let left = until.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        if self.stopped() {
            return Err(NativeAudioError::Cancelled);
        }
        Ok(())
    }

    fn install_media_playlist(&mut self, text: &str, base: &str) -> Result<(), NativeAudioError> {
        let playlist = parse_media_playlist(text, base).map_err(HlsError::into_native)?;
        self.loaded = Instant::now();
        // A live playlist is joined near its end, not hours back at its start.
        self.next_segment = if playlist.end_list {
            0
        } else {
            playlist.segments.len().saturating_sub(LIVE_EDGE_SEGMENTS)
        };
        self.last_sequence = None;
        crate::trace::stage(format_args!(
            "stage=hls playlist=media segments={} ended={} init={} target_s={}",
            playlist.segments.len(),
            playlist.end_list,
            playlist.map.is_some(),
            playlist.target_duration
        ));
        self.playlist = Some(playlist);
        Ok(())
    }

    fn refresh_live(&mut self, previous: &MediaPlaylist) -> Result<(), NativeAudioError> {
        let target = if previous.target_duration > 0.0 { previous.target_duration } else { 1.0 };
        // A live player's usual pace: one target duration after news, half of
        // it while there is none; counted from the last request.
        let interval = if self.grew { target } else { target / 2.0 };
        let due = Duration::from_secs_f64(interval.clamp(0.02, 10.0));
        self.wait(due.saturating_sub(self.loaded.elapsed()))?;
        self.loaded = Instant::now();
        let media_url = self.media_url.clone().unwrap_or_else(|| self.manifest_url.clone());
        let text = self.fetch_playlist_text(&media_url, "playlist")?;
        let next = parse_media_playlist(&text, &media_url).map_err(HlsError::into_native)?;
        let new_segments = match self.last_sequence {
            Some(last) => next.segments.iter().filter(|segment| segment.sequence > last).count(),
            None => next.segments.len(),
        };
        self.grew = new_segments > 0;
        if new_segments == 0 && !next.end_list && next.map == previous.map {
            let since = *self.stale_since.get_or_insert_with(Instant::now);
            let limit = Duration::from_secs_f64((target * 6.0).clamp(
                STALE_PLAYLIST_LIMIT.as_secs_f64() / 3.0,
                STALE_PLAYLIST_LIMIT.as_secs_f64(),
            ));
            if since.elapsed() > limit {
                return Err(NativeAudioError::StreamNetwork {
                    detail: "live playlist stopped updating".to_owned(),
                });
            }
        } else {
            self.stale_since = None;
        }
        self.next_segment = match self.last_sequence {
            Some(last) => next.segments.partition_point(|segment| segment.sequence <= last),
            None => 0,
        };
        self.playlist = Some(next);
        Ok(())
    }

    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, NativeAudioError> {
        loop {
            if self.stopped() {
                return Err(NativeAudioError::Cancelled);
            }
            if self.media_url.is_none() {
                let text = self.fetch_playlist_text(&self.manifest_url, "manifest")?;
                if is_master_playlist(&text) {
                    if let Ok(master) = parse_master_playlist(&text, &self.manifest_url) {
                        let mut codecs: Vec<&str> = master
                            .variants
                            .iter()
                            .flat_map(|variant| variant.codecs.iter().map(String::as_str))
                            .collect();
                        codecs.sort_unstable();
                        codecs.dedup();
                        crate::trace::stage(format_args!(
                            "stage=hls playlist=master variants={} audio_renditions={} codecs={}",
                            master.variants.len(),
                            master.audio.len(),
                            codecs.join("+")
                        ));
                    }
                    let media_url = select_master_url(&self.manifest_url, &text)
                        .map_err(HlsError::into_native)?;
                    self.check_url(&media_url)?;
                    let media_text = self.fetch_playlist_text(&media_url, "playlist")?;
                    self.media_url = Some(media_url.clone());
                    self.install_media_playlist(&media_text, &media_url)?;
                } else {
                    let url = self.manifest_url.clone();
                    self.media_url = Some(url.clone());
                    self.install_media_playlist(&text, &url)?;
                }
            }
            let playlist = self.playlist.clone().ok_or_else(|| NativeAudioError::Decode {
                detail: "HLS: media playlist missing".to_owned(),
            })?;
            self.chunk_seconds = 0.0;
            if let Some(map) = &playlist.map
                && self.emitted_map.as_deref() != Some(map.as_str())
            {
                let bytes = self.fetch_bytes(map, MAX_SEGMENT_BYTES, "init segment")?;
                self.emitted_map = Some(map.clone());
                if !bytes.is_empty() {
                    return Ok(Some(bytes));
                }
            }
            if self.next_segment < playlist.segments.len() {
                let segment = playlist.segments[self.next_segment].clone();
                let asked = Instant::now();
                let fetched = self.fetch_segment(&playlist, &segment);
                self.fetch_ms = asked.elapsed().as_millis();
                let bytes = match fetched {
                    Ok(bytes) => {
                        self.missing = 0;
                        bytes
                    }
                    // A live segment can drop out of the window: go on with the
                    // next one. Refusals (403, 429) are never passed over.
                    Err(
                        error @ (NativeAudioError::StreamRejected { status: 404 | 410, .. }
                        | NativeAudioError::StreamNetwork { .. }),
                    ) if !playlist.end_list && self.missing < MAX_MISSING_SEGMENTS => {
                        crate::trace::stage(format_args!(
                            "stage=hls skipped segment kind={}",
                            crate::fallback::error_label(&error)
                        ));
                        self.missing += 1;
                        Vec::new()
                    }
                    Err(error) => return Err(error),
                };
                if !self.container_logged && !bytes.is_empty() {
                    self.container_logged = true;
                    let adts = bytes.len() > 1 && bytes[0] == 0xff && bytes[1] & 0xf6 == 0xf0;
                    crate::trace::stage(format_args!(
                        "stage=hls audio={}",
                        if adts { "aac-adts" } else { "fmp4-or-other" }
                    ));
                }
                self.next_segment += 1;
                self.last_sequence = Some(segment.sequence);
                self.stale_since = None;
                if !bytes.is_empty() {
                    self.chunk_seconds = segment.duration;
                    return Ok(Some(bytes));
                }
                continue;
            }
            if playlist.end_list {
                return Ok(None);
            }
            self.refresh_live(&playlist)?;
        }
    }

    fn log_failure(&self, error: &NativeAudioError) {
        // A refused address is reported with its host, so those texts stay out
        // of the log; the others name only the stage and HTTP status.
        let detail = match error {
            NativeAudioError::Resolution(_) => String::new(),
            other => other.to_string(),
        };
        crate::trace::stage(format_args!(
            "stage=hls failed kind={} {detail}",
            crate::fallback::error_label(error)
        ));
    }
}

impl HlsSource {
    fn set_failure(&self, error: NativeAudioError) -> io::Error {
        let message = error.to_string();
        *self.failure.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
        io::Error::other(message)
    }
}

impl Drop for HlsSource {
    fn drop(&mut self) {
        self.ahead.closed.store(true, Ordering::Relaxed);
        self.ahead.changed.notify_all();
    }
}

impl Read for HlsSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.offset < self.buffer.len() {
                let count = (self.buffer.len() - self.offset).min(out.len());
                out[..count].copy_from_slice(&self.buffer[self.offset..self.offset + count]);
                self.offset += count;
                {
                    let mut head = self.head.lock().unwrap_or_else(|p| p.into_inner());
                    if head.len() < HEAD_BYTES {
                        let take = count.min(HEAD_BYTES - head.len());
                        head.extend_from_slice(&out[..take]);
                    }
                }
                return Ok(count);
            }
            self.buffer.clear();
            self.offset = 0;
            if self.stopped() {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "playback stopped"));
            }
            match self.take_chunk() {
                Ok(Some(bytes)) => {
                    self.started = true;
                    self.buffer = bytes;
                    self.offset = 0;
                }
                Ok(None) => return Ok(0),
                Err(NativeAudioError::Cancelled) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "playback stopped",
                    ));
                }
                Err(error) => return Err(self.set_failure(error)),
            }
        }
    }
}

impl Seek for HlsSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "live stream is not seekable"))
    }
}

impl MediaSource for HlsSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_playlist_prefers_the_default_audio_rendition() {
        let master = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="low",URI="audio-low.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio-en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS="avc1.4d401f,mp4a.40.2",AUDIO="a"
video.m3u8
"#;
        assert_eq!(
            select_master_url(
                "https://manifest.googlevideo.com/api/manifest/hls_variant/x/index.m3u8",
                master
            )
            .unwrap(),
            "https://manifest.googlevideo.com/api/manifest/hls_variant/x/audio-en.m3u8"
        );
    }

    #[test]
    fn master_playlist_falls_back_to_an_audio_only_variant_then_smallest_video() {
        let base = "https://manifest.googlevideo.com/a/b/master.m3u8";
        let audio_only = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=500000,CODECS="avc1.4d401f,mp4a.40.2"
muxed-high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS="mp4a.40.2"
audio-only.m3u8
"#;
        assert_eq!(
            select_master_url(base, audio_only).unwrap(),
            "https://manifest.googlevideo.com/a/b/audio-only.m3u8"
        );

        let muxed = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS="avc1.4d401f,mp4a.40.2"
high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300000,CODECS="avc1.4d401f,mp4a.40.2"
low.m3u8
"#;
        assert_eq!(
            select_master_url(base, muxed).unwrap(),
            "https://manifest.googlevideo.com/a/b/low.m3u8"
        );
    }

    #[test]
    fn media_playlist_parses_map_segments_sequences_and_byteranges() {
        let playlist = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:5
#EXT-X-MEDIA-SEQUENCE:42
#EXT-X-MAP:URI="init.mp4"
#EXTINF:4.5,
seg42.m4s
#EXT-X-DISCONTINUITY
#EXTINF:4.5,
seg43.m4s
#EXT-X-BYTERANGE:100@20
#EXTINF:4.5,
seg44.m4s
#EXT-X-ENDLIST
"#;
        let parsed =
            parse_media_playlist(playlist, "https://manifest.googlevideo.com/x/media.m3u8")
                .unwrap();
        assert_eq!(parsed.target_duration, 5.0);
        assert_eq!(parsed.media_sequence, 42);
        assert!(parsed.end_list);
        assert_eq!(parsed.map.as_deref(), Some("https://manifest.googlevideo.com/x/init.mp4"));
        assert_eq!(parsed.segments.len(), 3);
        assert_eq!(parsed.segments[0].sequence, 42);
        assert_eq!(parsed.segments[0].uri, "https://manifest.googlevideo.com/x/seg42.m4s");
        assert_eq!(parsed.segments[1].sequence, 43);
        assert!(parsed.segments[1].discontinuity);
        assert_eq!(
            parsed.segments[2].byte_range,
            Some(ByteRange { length: 100, offset: Some(20) })
        );
    }

    #[test]
    fn encrypted_hls_is_a_clear_unsupported_error() {
        let playlist = r#"#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:4.0,
seg.m4s
"#;
        let error = parse_media_playlist(playlist, "https://manifest.googlevideo.com/x/media.m3u8")
            .unwrap_err();
        assert!(matches!(error, HlsError::Unsupported(ref text) if text.contains("AES-128")));
    }

    #[test]
    fn relative_urls_resolve_against_the_playlist_origin() {
        let base =
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/id/x/index.m3u8?token=1";
        assert_eq!(
            resolve_url(base, "seg.m4s").as_deref(),
            Some("https://manifest.googlevideo.com/api/manifest/hls_playlist/id/x/seg.m4s")
        );
        assert_eq!(
            resolve_url(base, "/root/seg.m4s").as_deref(),
            Some("https://manifest.googlevideo.com/root/seg.m4s")
        );
        assert_eq!(
            resolve_url(base, "//rr1.googlevideo.com/seg.m4s").as_deref(),
            Some("https://rr1.googlevideo.com/seg.m4s")
        );
        assert_eq!(
            resolve_url(base, "https://rr2.googlevideo.com/seg.m4s").as_deref(),
            Some("https://rr2.googlevideo.com/seg.m4s")
        );
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0u8; 188];
        packet[0] = 0x47;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1f);
        packet[2] = pid as u8;
        packet[3] = 0x10; // payload only
        let count = payload.len().min(184);
        packet[4..4 + count].copy_from_slice(&payload[..count]);
        if count < 184 {
            // Fill with 0xff (not valid TS, but harmless payload stuffing here).
            packet[4 + count..].fill(0xff);
        }
        packet
    }

    fn psi_with_pointer(section: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8];
        out.extend_from_slice(section);
        out
    }

    fn pat_section() -> Vec<u8> {
        // table_id 0, section_length 13, tsid 1, version 0, section 0, last 0,
        // program 1 -> PMT PID 0x100, CRC (ignored).
        let mut section =
            vec![0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xe1, 0x00];
        section.extend_from_slice(&[0, 0, 0, 0]);
        section
    }

    fn pmt_section(stream_type: u8, pid: u16) -> Vec<u8> {
        let mut section = vec![
            0x02,
            0xb0,
            0x12,
            0x00,
            0x01,
            0xc1,
            0x00,
            0x00,
            0xe1,
            0x01,
            0xf0,
            0x00,
            stream_type,
            ((pid >> 8) as u8 & 0x1f) | 0xe0,
            pid as u8,
            0xf0,
            0x00,
        ];
        section.extend_from_slice(&[0, 0, 0, 0]);
        section
    }

    fn pes_packet(payload: &[u8]) -> Vec<u8> {
        let len = 3 + payload.len();
        let mut out = vec![0x00, 0x00, 0x01, 0xc0, (len >> 8) as u8, len as u8, 0x80, 0x00, 0x00];
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn mpeg_ts_segments_yield_the_aac_adts_elementary_stream() {
        // Two synthetic ADTS-looking frames (headers + payload); the demuxer
        // must strip PAT, PMT, TS and PES headers and concatenate the payload.
        let frame_a = [0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc, 0x11, 0x22, 0x33];
        let frame_b = [0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc, 0x44, 0x55];
        let mut ts = Vec::new();
        ts.extend(ts_packet(0, true, &psi_with_pointer(&pat_section())));
        ts.extend(ts_packet(0x100, true, &psi_with_pointer(&pmt_section(0x0f, 0x101))));
        let pes = pes_packet(&[frame_a.as_slice(), frame_b.as_slice()].concat());
        let mut chunks = pes.chunks(184);
        let first = chunks.next().unwrap();
        ts.extend(ts_packet(0x101, true, first));
        for chunk in chunks {
            ts.extend(ts_packet(0x101, false, chunk));
        }
        assert!(looks_like_ts(&ts));
        let out = demux_ts_audio(&ts).unwrap();
        assert_eq!(out, [frame_a.as_slice(), frame_b.as_slice()].concat());
    }

    #[test]
    fn mpeg_ts_latm_audio_is_reported_as_unsupported() {
        let mut ts = Vec::new();
        ts.extend(ts_packet(0, true, &psi_with_pointer(&pat_section())));
        ts.extend(ts_packet(0x100, true, &psi_with_pointer(&pmt_section(0x11, 0x101))));
        ts.extend(ts_packet(0x101, true, &pes_packet(&[0u8; 16])));
        let error = demux_ts_audio(&ts).unwrap_err();
        assert!(matches!(error, HlsError::Unsupported(ref text) if text.contains("LATM")));
    }

    #[test]
    fn a_stopped_hls_source_ends_a_read_loop() {
        let http = Http::new(Duration::from_secs(1), 1024);
        let (mut source, _, _) = HlsSource::new(
            http,
            "http://127.0.0.1:1/live.m3u8".to_owned(),
            "test".to_owned(),
            Arc::new(AtomicBool::new(true)),
            true,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(source.read(&mut [0u8; 8]).is_err()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn aac_low_complexity_wins_over_a_smaller_he_aac_variant() {
        let master = r#"#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=290000,CODECS="mp4a.40.5,avc1.4d400c",RESOLUTION=256x144
https://manifest.googlevideo.com/p/itag/91/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1200000,CODECS="mp4a.40.2,avc1.4d401e",RESOLUTION=640x360
https://manifest.googlevideo.com/p/itag/93/index.m3u8
"#;
        assert_eq!(
            select_master_url("https://manifest.googlevideo.com/m/index.m3u8", master).unwrap(),
            "https://manifest.googlevideo.com/p/itag/93/index.m3u8"
        );
    }

    #[test]
    fn packed_audio_loses_its_id3_tag() {
        let mut data = b"ID3\x04\0\0\0\0\0\x03abc".to_vec();
        data.extend_from_slice(&[0xff, 0xf1, 1, 2]);
        assert_eq!(strip_id3(data), [0xff, 0xf1, 1, 2]);
    }

    /// A live window of six segments, s900 to s905. `rule` gives the status of
    /// a segment and how long its answer takes; `seen` records every request.
    fn window_server_with(rule: fn(&str) -> (u16, u64), seen: Arc<Mutex<Vec<String>>>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 2 {
                    line.clear();
                }
                let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                seen.lock().unwrap().push(path.clone());
                let (status, body) = if path == "/live.m3u8" {
                    let mut text = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:900\n\
                        #EXT-X-DISCONTINUITY-SEQUENCE:0\n"
                        .to_owned();
                    for n in 900..906 {
                        text.push_str(&format!(
                            "#EXT-X-PROGRAM-DATE-TIME:2030-01-01T00:00:00.000+00:00\n\
                             #EXTINF:5.0,\ns{n}.aac\n"
                        ));
                    }
                    (200, text)
                } else {
                    let (status, delay) = rule(&path);
                    std::thread::sleep(Duration::from_millis(delay));
                    (status, if status == 200 { path } else { String::new() })
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{address}/live.m3u8")
    }

    /// The fifth segment is gone.
    fn window_server() -> String {
        window_server_with(|path| (if path == "/s904.aac" { 404 } else { 200 }, 0), Arc::default())
    }

    fn source_for(url: String) -> (HlsSource, Arc<Mutex<Option<NativeAudioError>>>) {
        let http = Http::new(Duration::from_secs(10), 1 << 20);
        let stop = Arc::new(AtomicBool::new(false));
        let (source, failure, _) = HlsSource::new(http, url, "test".to_owned(), stop, true);
        (source, failure)
    }

    #[test]
    fn a_refused_segment_stops_fetching_without_asking_again() {
        let rules: [(u16, fn(&str) -> (u16, u64)); 2] = [
            (403, |path| (if path == "/s904.aac" { 403 } else { 200 }, 0)),
            (429, |path| (if path == "/s904.aac" { 429 } else { 200 }, 0)),
        ];
        for (status, rule) in rules {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (mut source, failure) = source_for(window_server_with(rule, Arc::clone(&seen)));
            let mut out = [0u8; 64];
            // What was queued before the refusal may or may not be handed out.
            while source.read(&mut out).is_ok_and(|read| read > 0) {}
            assert!(source.read(&mut out).is_err());
            assert!(matches!(
                *failure.lock().unwrap(),
                Some(NativeAudioError::StreamRejected { status: got, .. }) if got == status
            ));
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(*seen.lock().unwrap(), ["/live.m3u8", "/s903.aac", "/s904.aac"]);
        }
    }

    #[test]
    fn after_running_dry_playback_waits_for_ten_seconds_of_audio() {
        let (mut source, _) = source_for(window_server_with(
            |path| match path {
                "/s904.aac" => (200, 2500),
                "/s905.aac" => (200, 1500),
                _ => (200, 0),
            },
            Arc::default(),
        ));
        let mut out = [0u8; 64];
        let read = source.read(&mut out).unwrap();
        assert_eq!(&out[..read], b"/s903.aac");
        // s904 alone is 5 s, so it is held back until s905 is there too.
        let asked = Instant::now();
        let read = source.read(&mut out).unwrap();
        assert_eq!(&out[..read], b"/s904.aac");
        assert!(asked.elapsed() >= Duration::from_millis(3500), "{:?}", asked.elapsed());
        let asked = Instant::now();
        let read = source.read(&mut out).unwrap();
        assert_eq!(&out[..read], b"/s905.aac");
        assert!(asked.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn live_playback_joins_near_the_edge_and_passes_a_missing_segment() {
        let http = Http::new(Duration::from_secs(5), 1 << 20);
        let (mut source, _, _) = HlsSource::new(
            http,
            window_server(),
            "test".to_owned(),
            Arc::new(AtomicBool::new(false)),
            true,
        );
        let mut out = [0u8; 64];
        for expected in [&b"/s903.aac"[..], b"/s905.aac"] {
            let read = source.read(&mut out).unwrap();
            assert_eq!(&out[..read], expected);
        }
    }

    /// A station publishing one 5 s segment every 5 s of real time, answering
    /// after 0.3 to 1.1 s and now and then after 2.5 s.
    fn station() -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let born = Instant::now();
        std::thread::spawn(move || {
            for (count, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap() > 2 {
                        line.clear();
                    }
                    let path = first.split(' ').nth(1).unwrap_or("").to_owned();
                    let delay = if count % 23 == 17 { 2500 } else { 300 + (count * 397) % 800 };
                    std::thread::sleep(Duration::from_millis(delay as u64));
                    let body = if path == "/live.m3u8" {
                        let newest = 5 + born.elapsed().as_secs() / 5;
                        let mut text = format!(
                            "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:{}\n",
                            newest - 5
                        );
                        for n in newest - 5..=newest {
                            text.push_str(&format!("#EXTINF:5.0,\ns{n}.aac\n"));
                        }
                        text
                    } else {
                        path
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        format!("http://{address}/live.m3u8")
    }

    /// Plays the station through a model of the output, which holds 1.9 s.
    /// `YTM_HLS_SOAK_S` sets the length.
    #[test]
    #[ignore = "runs in real time for minutes"]
    fn a_station_plays_for_minutes_without_running_dry() {
        const HELD: Duration = Duration::from_millis(1900);
        let minutes = std::env::var("YTM_HLS_SOAK_S").ok().and_then(|v| v.parse().ok());
        let length = Duration::from_secs(minutes.unwrap_or(300));
        let http = Http::new(Duration::from_secs(10), 1 << 20);
        let (mut source, _, stats) = HlsSource::new(
            http,
            station(),
            "test".to_owned(),
            Arc::new(AtomicBool::new(false)),
            true,
        );
        let mut out = [0u8; 64];
        let began = Instant::now();
        let mut played_until: Option<Instant> = None;
        let (mut dry, mut silent, mut segments) = (0, Duration::ZERO, 0);
        let mut first = Duration::ZERO;
        while began.elapsed() < length {
            let read = source.read(&mut out).unwrap();
            assert!(read > 0);
            let now = Instant::now();
            let end = played_until.unwrap_or(now);
            if segments == 0 {
                first = began.elapsed();
            } else if now > end {
                dry += 1;
                silent += now - end;
            }
            let end = end.max(now) + Duration::from_secs(5);
            played_until = Some(end);
            segments += 1;
            std::thread::sleep((end - HELD).saturating_duration_since(Instant::now()));
        }
        let requests = stats.lock().unwrap().requests;
        println!(
            "played_s={} segments={segments} requests={requests} first_ms={} underruns={dry} silent_ms={}",
            length.as_secs(),
            first.as_millis(),
            silent.as_millis()
        );
        assert_eq!(dry, 0, "the output ran dry");
    }
}
