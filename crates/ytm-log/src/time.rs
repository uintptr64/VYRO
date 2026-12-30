//! Timestamps for log lines.
//!
//! The file format needs `[y-m-d h:i:s.ms]`. The original got that string from Electron's
//! clock, i.e. **local time**; a Rust rewrite has no portable local-time library worth its
//! weight here (a timezone database is larger than this crate), so lines carry **UTC** and the
//! format is otherwise identical. Recorded as a deviation in the crate docs.
//!
//! The Gregorian conversion is Howard Hinnant's `civil_from_days`, which is exact for every
//! date the app can produce and needs no tables.

use std::time::{SystemTime, UNIX_EPOCH};

/// An instant, in milliseconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    unix_millis: i64,
}

/// A [`Timestamp`] broken into calendar fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    /// Full year.
    pub year: i64,
    /// Month, 1–12.
    pub month: u32,
    /// Day of month, 1–31.
    pub day: u32,
    /// Hour, 0–23.
    pub hour: u32,
    /// Minute, 0–59.
    pub minute: u32,
    /// Second, 0–59.
    pub second: u32,
    /// Millisecond, 0–999.
    pub millisecond: u32,
}

impl Timestamp {
    /// The current time.
    ///
    /// A clock before the epoch is represented with a negative offset rather than panicking: a
    /// log line with an odd timestamp is more useful than a crash inside the logger.
    pub fn now() -> Self {
        let unix_millis = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
            Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
        };
        Self { unix_millis }
    }

    /// A timestamp from milliseconds since the epoch.
    pub const fn from_unix_millis(unix_millis: i64) -> Self {
        Self { unix_millis }
    }

    /// Milliseconds since the epoch.
    pub const fn unix_millis(self) -> i64 {
        self.unix_millis
    }

    /// The broken-down UTC fields.
    pub fn parts(self) -> Parts {
        let total_seconds = self.unix_millis.div_euclid(1_000);
        let millisecond = self.unix_millis.rem_euclid(1_000) as u32;
        let days = total_seconds.div_euclid(86_400);
        let second_of_day = total_seconds.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Parts {
            year,
            month,
            day,
            hour: (second_of_day / 3_600) as u32,
            minute: ((second_of_day % 3_600) / 60) as u32,
            second: (second_of_day % 60) as u32,
            millisecond,
        }
    }

    /// `y-m-d h:i:s.ms`, zero-padded, in UTC.
    ///
    /// Matches the original's file format field-for-field (F339), with padding made
    /// consistent so lines also sort lexicographically by time.
    pub fn format_electron_file(self) -> String {
        let Parts { year, month, day, hour, minute, second, millisecond } = self.parts();
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millisecond:03}")
    }

    /// `y-m-d h:i:s` in UTC, for a message that wants a short stamp.
    pub fn format_short(self) -> String {
        let Parts { year, month, day, hour, minute, second, .. } = self.parts();
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
    }

    /// ISO-8601 in UTC, for a line that has to be machine-readable.
    pub fn format_rfc3339(self) -> String {
        let Parts { year, month, day, hour, minute, second, millisecond } = self.parts();
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z")
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.format_electron_file())
    }
}

/// Days since the epoch → `(year, month, day)`, proleptic Gregorian.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_epoch_is_the_first_of_january_1970() {
        let stamp = Timestamp::from_unix_millis(0);
        assert_eq!(stamp.format_electron_file(), "1970-01-01 00:00:00.000");
        assert_eq!(stamp.format_rfc3339(), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn a_known_instant_formats_correctly() {
        // 2027-01-15T08:00:00.123Z
        let stamp = Timestamp::from_unix_millis(1_800_000_000_123);
        assert_eq!(stamp.format_electron_file(), "2027-01-15 08:00:00.123");
        assert_eq!(stamp.format_short(), "2027-01-15 08:00:00");
    }

    #[test]
    fn leap_days_and_year_boundaries_are_right() {
        // 2024-02-29T12:00:00Z = 1709208000
        assert_eq!(
            Timestamp::from_unix_millis(1_709_208_000_000).format_electron_file(),
            "2024-02-29 12:00:00.000"
        );
        // 1999-12-31T23:59:59.999Z = 946684799999
        assert_eq!(
            Timestamp::from_unix_millis(946_684_799_999).format_electron_file(),
            "1999-12-31 23:59:59.999"
        );
    }

    #[test]
    fn negative_instants_do_not_wrap() {
        assert_eq!(
            Timestamp::from_unix_millis(-1_000).format_electron_file(),
            "1969-12-31 23:59:59.000"
        );
    }

    #[test]
    fn now_is_after_the_epoch_and_round_trips() {
        let now = Timestamp::now();
        assert!(now.unix_millis() > 1_700_000_000_000);
        assert_eq!(Timestamp::from_unix_millis(now.unix_millis()), now);
    }

    #[test]
    fn formatted_lines_sort_lexicographically_by_time() {
        let earlier = Timestamp::from_unix_millis(1_800_000_000_123).format_electron_file();
        let later = Timestamp::from_unix_millis(1_800_000_001_000).format_electron_file();
        assert!(earlier < later);
        let across_month =
            Timestamp::from_unix_millis(1_800_000_000_000 + 20 * 86_400_000).format_electron_file();
        assert!(earlier < across_month);
    }
}
