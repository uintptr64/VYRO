//! Hashed sparse features for the online logistic regression.

use crate::model::{SongRef, Source};
use crate::rng::{FNV_OFFSET, fnv_bytes};

/// Power-of-two feature space. Small enough for a tiny file and fast dots.
pub(crate) const FEATURE_DIM: usize = 4096;
const FEATURE_MASK: usize = FEATURE_DIM - 1;
/// Upper bound of features per song: bias + 4 artists + album + source kind +
/// trend bucket + duration bucket + explicit + era = 11.
pub(crate) const MAX_FEATURES: usize = 12;

/// Sparse feature indices (all values are 1.0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FeatureVec {
    idx: [u16; MAX_FEATURES],
    len: usize,
}

impl FeatureVec {
    fn new() -> Self {
        Self { idx: [0; MAX_FEATURES], len: 0 }
    }

    fn push(&mut self, index: usize) {
        if self.len < MAX_FEATURES {
            self.idx[self.len] = (index & FEATURE_MASK) as u16;
            self.len += 1;
        }
    }

    pub(crate) fn indices(&self) -> &[u16] {
        &self.idx[..self.len]
    }

    fn set(&mut self, pos: usize, index: u16) {
        if pos < self.len {
            self.idx[pos] = index;
        }
    }
}

/// Hashed song features with the trend-bucket slot left as a placeholder.
/// Cached on each candidate and refreshed only when its metadata/source changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StaticFeatures {
    indices: FeatureVec,
    trend_slot: u8,
}

impl Default for StaticFeatures {
    fn default() -> Self {
        Self { indices: FeatureVec::new(), trend_slot: 0 }
    }
}

impl StaticFeatures {
    /// Fill the cached trend-bucket slot and return the complete feature vector.
    pub(crate) fn with_trend(&self, bucket: u8) -> FeatureVec {
        let mut out = self.indices;
        out.set(self.trend_slot as usize, trend_feature_index(bucket));
        out
    }
}

fn push_tagged(out: &mut FeatureVec, tag: &[u8], value: &[u8]) {
    let mut h = fnv_bytes(FNV_OFFSET, tag);
    h = fnv_bytes(h, &[0xff]);
    // Case-insensitive ASCII keeps "Artist" and "artist" on the same feature.
    for &b in value {
        let lower = if b.is_ascii_uppercase() { b + 32 } else { b };
        h = fnv_bytes(h, &[lower]);
    }
    out.push((h as usize) & FEATURE_MASK);
}

fn push_u32(out: &mut FeatureVec, tag: &[u8], value: u32) {
    let mut h = fnv_bytes(FNV_OFFSET, tag);
    h = fnv_bytes(h, &[0xff]);
    h = fnv_bytes(h, &value.to_le_bytes());
    out.push((h as usize) & FEATURE_MASK);
}

/// Build the hashed features for a song in a candidate context.
pub(crate) fn static_features(song: &SongRef, source: &Source) -> StaticFeatures {
    let mut out = FeatureVec::new();
    // Bias.
    out.push(0);

    // Artists (up to four).
    if song.artists.is_empty() {
        push_tagged(&mut out, b"artist", b"unknown");
    } else {
        for artist in song.artists.iter().take(4) {
            let key = artist.0.as_deref().filter(|s| !s.is_empty()).unwrap_or(artist.1.as_str());
            push_tagged(&mut out, b"artist", key.as_bytes());
        }
    }

    // Album.
    match &song.album {
        Some((id, name)) => {
            let key = id.as_deref().filter(|s| !s.is_empty()).unwrap_or(name.as_str());
            push_tagged(&mut out, b"album", key.as_bytes());
        }
        None => push_tagged(&mut out, b"album", b"none"),
    }

    // Source kind.
    push_tagged(&mut out, b"source", source.kind_str().as_bytes());

    // Trend bucket placeholder, filled by `with_trend`.
    let trend_slot = out.len as u8;
    out.push(0);

    // Duration bucket: unknown, <2 min, 2-4 min, 4-7 min, >7 min.
    let duration_bucket = match song.duration_secs {
        None => 0,
        Some(s) if s < 120 => 1,
        Some(s) if s < 240 => 2,
        Some(s) if s < 420 => 3,
        Some(_) => 4,
    };
    push_u32(&mut out, b"duration", duration_bucket);

    // Explicit flag.
    push_u32(&mut out, b"explicit", u32::from(song.explicit));

    // Era: a plausible 4-digit year in the album or title when one exists.
    let era = extract_year(song)
        .map(|year| year / 10)
        .unwrap_or(if matches!(source, Source::NewRelease) { 250 } else { 255 });
    push_u32(&mut out, b"era", era);

    StaticFeatures { indices: out, trend_slot }
}

fn trend_feature_index(bucket: u8) -> u16 {
    let mut h = fnv_bytes(FNV_OFFSET, b"trend");
    h = fnv_bytes(h, &[0xff]);
    h = fnv_bytes(h, &(bucket as u32).to_le_bytes());
    (h as usize & FEATURE_MASK) as u16
}

/// Build the complete hashed feature vector for a song in a candidate context.
pub(crate) fn candidate_features(song: &SongRef, source: &Source, trend_bucket: u8) -> FeatureVec {
    static_features(song, source).with_trend(trend_bucket)
}

/// Find a 4-digit year between 1950 and 2035 in the album or title.
fn extract_year(song: &SongRef) -> Option<u32> {
    let album = song.album.as_ref().map(|(id, name)| (id.as_deref().unwrap_or(""), name.as_str()));
    if let Some((id, name)) = album {
        if let Some(y) = find_year(id) {
            return Some(y);
        }
        if let Some(y) = find_year(name) {
            return Some(y);
        }
    }
    find_year(&song.title)
}

fn find_year(s: &str) -> Option<u32> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit())
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit())
        {
            let year = bytes[i..i + 4].iter().fold(0u32, |acc, &b| acc * 10 + u32::from(b - b'0'));
            if (1950..=2035).contains(&year) {
                return Some(year);
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, album: Option<&str>, duration: Option<u32>, explicit: bool) -> SongRef {
        SongRef {
            video_id: "id".into(),
            title: title.into(),
            artists: vec![(None, "Artist".into())],
            album: album.map(|a| (None, a.to_string())),
            duration_secs: duration,
            artwork_url: None,
            explicit,
        }
    }

    #[test]
    fn features_are_bounded_and_distinguish_attributes() {
        let base = candidate_features(
            &song("Song", Some("Album"), Some(200), false),
            &Source::Home { shelf: "h".into() },
            1,
        );
        assert!(base.indices().len() <= MAX_FEATURES);
        assert!(base.indices().iter().all(|&i| (i as usize) < FEATURE_DIM));
        assert!(base.indices().contains(&0));

        let longer = candidate_features(
            &song("Song", Some("Album"), Some(500), false),
            &Source::Home { shelf: "h".into() },
            1,
        );
        assert_ne!(base.indices(), longer.indices());

        let explicit = candidate_features(
            &song("Song", Some("Album"), Some(200), true),
            &Source::Home { shelf: "h".into() },
            1,
        );
        assert_ne!(base.indices(), explicit.indices());

        let era = candidate_features(
            &song("Song (1999)", Some("Album (1999)"), Some(200), false),
            &Source::Home { shelf: "h".into() },
            1,
        );
        assert_ne!(base.indices(), era.indices());

        let trend = candidate_features(
            &song("Song", Some("Album"), Some(200), false),
            &Source::Home { shelf: "h".into() },
            3,
        );
        assert_ne!(base.indices(), trend.indices());
    }

    #[test]
    fn year_extraction_and_era_fallbacks() {
        assert_eq!(find_year("Album (1999)"), Some(1999));
        assert_eq!(find_year("2001: A Song"), Some(2001));
        assert_eq!(find_year("1234"), None);
        assert_eq!(find_year("no year"), None);
        assert_eq!(extract_year(&song("Song (1984)", Some("Album"), None, false)), Some(1984));
        // Era bucket 250 for new releases without a year, 255 for unknown.
        let nr = candidate_features(&song("Song", None, None, false), &Source::NewRelease, 0);
        let other = candidate_features(&song("Song", None, None, false), &Source::Library, 0);
        assert_ne!(nr.indices(), other.indices());
    }
}
