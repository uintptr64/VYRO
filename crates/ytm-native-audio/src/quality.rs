//! Which of the offered audio formats to play.
//!
//! Pure: the resolver lists what YouTube really offered, the user says what they
//! want, and [`select`] answers with a choice and a reason. Nothing here talks
//! to the network or knows about clients and accounts, so formats a signed-in
//! route adds later (141, 774) are used as soon as they are in the list.
//!
//! Bitrates are never compared across codecs as they stand: every format gets an
//! Opus-equivalent score first ([`score`]).

use crate::resolver::AudioCodec;

/// Whether this build has a route that can be offered Premium formats (see
/// [`crate::premium`]); it enables the "Premium quality" setting.
pub const fn premium_streams_available() -> bool {
    true
}

/// How much quality (and data) the user wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityLevel {
    /// The best format offered.
    #[default]
    Best,
    /// The best standard format (Opus up to about 160, AAC about 128 kbps).
    High,
    /// About 70 kbps Opus.
    Normal,
    /// About 50 kbps.
    DataSaver,
}

impl QualityLevel {
    /// Every level, best first.
    pub const ALL: [Self; 4] = [Self::Best, Self::High, Self::Normal, Self::DataSaver];

    /// The stored settings value.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::High => "high",
            Self::Normal => "normal",
            Self::DataSaver => "data-saver",
        }
    }

    /// Reads a stored value; anything unknown is the default.
    pub fn from_id(id: &str) -> Self {
        Self::ALL.into_iter().find(|level| level.id() == id).unwrap_or_default()
    }

    /// The name shown to the user.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Best => "Best available",
            Self::High => "High",
            Self::Normal => "Normal",
            Self::DataSaver => "Data saver",
        }
    }

    /// Highest Opus-equivalent score this level accepts.
    const fn ceiling(self) -> u64 {
        match self {
            Self::Best => u64::MAX,
            Self::High => 185_000,
            Self::Normal => 95_000,
            Self::DataSaver => 60_000,
        }
    }
}

/// Which codec the user wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatPreference {
    /// Whichever sounds better.
    #[default]
    Automatic,
    /// Opus when offered.
    Opus,
    /// AAC when offered.
    Aac,
}

impl FormatPreference {
    /// Every preference.
    pub const ALL: [Self; 3] = [Self::Automatic, Self::Opus, Self::Aac];

    /// The stored settings value.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Automatic => "auto",
            Self::Opus => "opus",
            Self::Aac => "aac",
        }
    }

    /// Reads a stored value; anything unknown is the default.
    pub fn from_id(id: &str) -> Self {
        Self::ALL.into_iter().find(|format| format.id() == id).unwrap_or_default()
    }

    /// The name shown to the user.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Automatic => "Automatic",
            Self::Opus => "Opus",
            Self::Aac => "AAC",
        }
    }
}

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QualityPreference {
    /// Quality level.
    pub level: QualityLevel,
    /// Codec preference.
    pub format: FormatPreference,
    /// "Premium quality": stream with the user's account. Read by the route that
    /// picks clients; selection itself uses whatever was offered.
    pub premium: bool,
}

/// One format as offered.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFormat {
    /// YouTube format itag.
    pub itag: u32,
    /// Codec, or `None` for one this player cannot decode.
    pub codec: Option<AudioCodec>,
    /// Real average bitrate in bits per second, if given.
    pub bitrate_bps: Option<u64>,
    /// Sample rate in Hz, if given.
    pub sample_rate: Option<u32>,
    /// Channel count, if given.
    pub channels: Option<u8>,
    /// Dynamic range compressed variant.
    pub drc: bool,
    /// Loudness relative to YouTube's reference level, in dB.
    pub loudness_db: Option<f32>,
    /// DRM protected.
    pub protected: bool,
    /// HE-AAC: only its narrow-band core is decoded.
    pub reduced: bool,
}

/// Why a format was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// It is what was asked for.
    AsRequested,
    /// The preferred codec is not offered, so the other one is used.
    OtherCodec,
    /// Nothing is offered at or below the level; this is the closest.
    NearestAbove,
    /// Only a narrow-band (HE-AAC) or compressed (DRC) version can be played.
    Reduced,
}

/// The choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// Index into the offered list.
    pub index: usize,
    /// Why.
    pub reason: Reason,
}

impl Selection {
    /// One short line when the wish could not be met.
    pub fn note(&self, preference: QualityPreference, chosen: &AudioFormat) -> Option<String> {
        let codec = match chosen.codec {
            Some(AudioCodec::Aac) => "AAC",
            _ => "Opus",
        };
        match self.reason {
            Reason::OtherCodec => Some(format!(
                "{} isn't offered for this song, so it plays in {codec}.",
                preference.format.label()
            )),
            Reason::NearestAbove => Some(format!(
                "Nothing as small as {} is offered for this song; playing the closest.",
                preference.level.label()
            )),
            Reason::Reduced => {
                Some("Only a reduced version of this song can be played.".to_owned())
            }
            Reason::AsRequested => None,
        }
    }
}

/// Bitrate assumed when YouTube gives none.
fn nominal_bps(itag: u32) -> u64 {
    match itag {
        139 => 48_000,
        140 => 128_000,
        141 | 774 => 256_000,
        249 => 50_000,
        250 => 70_000,
        251 => 160_000,
        _ => 64_000,
    }
}

fn format_bps(format: &AudioFormat) -> u64 {
    format
        .bitrate_bps
        .filter(|&bps| bps > 0)
        .unwrap_or_else(|| nominal_bps(format.itag))
        .min(10_000_000)
}

/// Opus-equivalent bits per second: AAC-LC needs about a quarter more than Opus
/// for the same quality.
pub fn score(format: &AudioFormat) -> u64 {
    let bps = format_bps(format);
    match format.codec {
        Some(AudioCodec::Aac) if !format.reduced => bps * 4 / 5,
        // The HE-AAC core alone is far worse than its bitrate suggests (the
        // decoder drops the SBR high band and only plays the narrow-band core).
        Some(AudioCodec::Aac) => bps / 2,
        _ => bps,
    }
}

fn playable(format: &AudioFormat) -> bool {
    !format.protected
        && format.codec.is_some()
        && format.channels.is_none_or(|channels| (1..=2).contains(&channels))
}

/// Picks the format to play. `None` only when nothing offered can be played.
pub fn select(formats: &[AudioFormat], preference: QualityPreference) -> Option<Selection> {
    rank(formats, preference).into_iter().next()
}

/// Every playable format in the order it should be tried (the first may turn out
/// to have no usable URL).
pub fn rank(formats: &[AudioFormat], preference: QualityPreference) -> Vec<Selection> {
    let wanted = match preference.format {
        FormatPreference::Automatic => None,
        FormatPreference::Opus => Some(AudioCodec::Opus),
        FormatPreference::Aac => Some(AudioCodec::Aac),
    };
    let ceiling = preference.level.ceiling();
    let mut ranked: Vec<usize> =
        (0..formats.len()).filter(|&index| playable(&formats[index])).collect();
    ranked.sort_by_key(|&index| {
        let format = &formats[index];
        let score = score(format);
        let above = score > ceiling;
        (
            wanted.is_some() && format.codec != wanted,
            format.drc,
            // The narrow-band core is only a sensible choice to save data.
            format.reduced && preference.level != QualityLevel::DataSaver,
            above,
            // Within the ceiling the best quality; above it the smallest
            // actual stream (a high-bitrate HE-AAC file is still a big file
            // even though only its narrow-band core can be decoded).
            if above { format_bps(format) } else { u64::MAX - score },
            format.codec != Some(AudioCodec::Opus),
            std::cmp::Reverse((format.sample_rate, format.channels)),
        )
    });
    ranked
        .into_iter()
        .map(|index| {
            let format = &formats[index];
            let reason = if wanted.is_some() && format.codec != wanted {
                Reason::OtherCodec
            } else if format.drc || (format.reduced && preference.level != QualityLevel::DataSaver)
            {
                Reason::Reduced
            } else if score(format) > ceiling {
                Reason::NearestAbove
            } else {
                Reason::AsRequested
            };
            Selection { index, reason }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(itag: u32, kbps: u64) -> AudioFormat {
        let codec = match itag {
            139..=141 => AudioCodec::Aac,
            _ => AudioCodec::Opus,
        };
        AudioFormat {
            itag,
            codec: Some(codec),
            bitrate_bps: Some(kbps * 1000),
            sample_rate: Some(if codec == AudioCodec::Aac { 44_100 } else { 48_000 }),
            channels: Some(2),
            drc: false,
            loudness_db: None,
            protected: false,
            reduced: itag == 139,
        }
    }

    /// What the owner's signed-out run really offered.
    fn free() -> Vec<AudioFormat> {
        vec![format(139, 48), format(140, 128), format(249, 50), format(250, 70), format(251, 141)]
    }

    fn premium() -> Vec<AudioFormat> {
        let mut formats = free();
        formats.extend([format(141, 256), format(774, 256)]);
        formats
    }

    fn pick(formats: &[AudioFormat], level: QualityLevel, format: FormatPreference) -> u32 {
        let preference = QualityPreference { level, format, premium: false };
        formats[select(formats, preference).unwrap().index].itag
    }

    #[test]
    fn every_level_and_format_on_the_free_list() {
        use FormatPreference::{Aac, Automatic, Opus};
        use QualityLevel::{Best, DataSaver, High, Normal};
        for (level, format, itag) in [
            (Best, Automatic, 251),
            (High, Automatic, 251),
            (Normal, Automatic, 250),
            (DataSaver, Automatic, 249),
            (Best, Opus, 251),
            (High, Opus, 251),
            (Normal, Opus, 250),
            (DataSaver, Opus, 249),
            (Best, Aac, 140),
            (High, Aac, 140),
            (Normal, Aac, 140),
            (DataSaver, Aac, 139),
        ] {
            assert_eq!(pick(&free(), level, format), itag, "{level:?} {format:?}");
        }
    }

    #[test]
    fn premium_formats_are_used_when_offered_and_only_by_best() {
        use FormatPreference::{Aac, Automatic, Opus};
        use QualityLevel::{Best, High, Normal};
        assert_eq!(pick(&premium(), Best, Automatic), 774);
        assert_eq!(pick(&premium(), Best, Opus), 774);
        assert_eq!(pick(&premium(), Best, Aac), 141);
        assert_eq!(pick(&premium(), High, Automatic), 251);
        assert_eq!(pick(&premium(), High, Aac), 140);
        assert_eq!(pick(&premium(), Normal, Automatic), 250);
        // Only AAC Premium offered: 256 kbps AAC beats 160 kbps Opus.
        let mut formats = free();
        formats.push(format(141, 256));
        assert_eq!(pick(&formats, Best, Automatic), 141);
    }

    #[test]
    fn premium_opus_is_preferred_over_premium_aac() {
        let offered = [format(141, 256), format(774, 256), format(251, 160)];
        assert_eq!(pick(&offered, QualityLevel::Best, FormatPreference::Automatic), 774);
        assert_eq!(pick(&offered, QualityLevel::Best, FormatPreference::Aac), 141);
    }

    #[test]
    fn codecs_are_not_compared_by_bitrate_alone() {
        let auto = (QualityLevel::Best, FormatPreference::Automatic);
        assert_eq!(pick(&[format(140, 130), format(251, 110)], auto.0, auto.1), 251);
        assert_eq!(pick(&[format(140, 128), format(251, 128)], auto.0, auto.1), 251);
        assert_eq!(pick(&[format(140, 128), format(250, 70)], auto.0, auto.1), 140);
    }

    #[test]
    fn protected_undecodable_and_surround_are_never_chosen() {
        let mut formats = premium();
        formats[6].protected = true; // 774
        formats[5].codec = None; // 141
        formats[4].channels = Some(6); // 251
        assert_eq!(pick(&formats, QualityLevel::Best, FormatPreference::Automatic), 140);
        for format in &mut formats {
            format.protected = true;
        }
        assert_eq!(select(&formats, QualityPreference::default()), None);
        assert_eq!(select(&[], QualityPreference::default()), None);
    }

    #[test]
    fn the_non_drc_version_wins_and_drc_is_still_played_when_alone() {
        let mut drc = format(251, 150);
        drc.drc = true;
        let formats = vec![drc.clone(), format(251, 141)];
        assert_eq!(select(&formats, QualityPreference::default()).unwrap().index, 1);
        let alone = select(&[drc], QualityPreference::default()).unwrap();
        assert_eq!(alone.reason, Reason::Reduced);
    }

    #[test]
    fn a_missing_wish_falls_back_to_the_nearest_and_says_so() {
        let preference = QualityPreference {
            level: QualityLevel::Best,
            format: FormatPreference::Aac,
            premium: false,
        };
        let formats = vec![format(251, 141)];
        let choice = select(&formats, preference).unwrap();
        assert_eq!(choice.reason, Reason::OtherCodec);
        assert_eq!(
            choice.note(preference, &formats[0]).unwrap(),
            "AAC isn't offered for this song, so it plays in Opus."
        );
        let preference =
            QualityPreference { level: QualityLevel::DataSaver, ..QualityPreference::default() };
        let formats = vec![format(251, 141), format(250, 70)];
        let choice = select(&formats, preference).unwrap();
        assert_eq!((choice.index, choice.reason), (1, Reason::NearestAbove));
        assert!(choice.note(preference, &formats[1]).unwrap().contains("Data saver"));
    }

    #[test]
    fn missing_bitrates_use_the_nominal_rate_of_the_itag() {
        let mut formats = free();
        for format in &mut formats {
            format.bitrate_bps = None;
        }
        assert_eq!(pick(&formats, QualityLevel::Best, FormatPreference::Automatic), 251);
        assert_eq!(pick(&formats, QualityLevel::Normal, FormatPreference::Automatic), 250);
    }

    #[test]
    fn stored_ids_round_trip_and_unknown_values_are_the_default() {
        for level in QualityLevel::ALL {
            assert_eq!(QualityLevel::from_id(level.id()), level);
        }
        for format in FormatPreference::ALL {
            assert_eq!(FormatPreference::from_id(format.id()), format);
        }
        assert_eq!(QualityLevel::from_id("lossless"), QualityLevel::Best);
        assert_eq!(FormatPreference::from_id(""), FormatPreference::Automatic);
    }
    #[test]
    fn a_high_bitrate_he_aac_core_does_not_beat_full_band_opus_at_data_saver() {
        let mut reduced = format(140, 128);
        reduced.reduced = true;
        let offered = [reduced.clone(), format(250, 70)];
        // Both streams are above the 60 kbps ceiling (the reduced AAC file is
        // 128 kbps); the smaller actual stream, Opus 70, is chosen.
        assert_eq!(pick(&offered, QualityLevel::DataSaver, FormatPreference::Automatic), 250);
        // When nothing else is offered the reduced format still plays.
        let alone = select(&[reduced], QualityPreference::default()).unwrap();
        assert_eq!(alone.reason, Reason::Reduced);
    }

    #[test]
    fn a_reduced_format_is_never_preferred_to_a_lower_bitrate_full_band_one() {
        let mut reduced = format(139, 48);
        reduced.reduced = true;
        let offered = [reduced, format(249, 50)];
        assert_eq!(pick(&offered, QualityLevel::DataSaver, FormatPreference::Automatic), 249);
        assert_eq!(pick(&offered, QualityLevel::Best, FormatPreference::Automatic), 249);
    }
}
