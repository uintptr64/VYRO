//! Pure formatting helpers shared by `build.rs` and the `build_info` unit tests.
//!
//! This file is compiled twice: once as part of the crate (under `cfg(test)`) and once
//! by `build.rs` (with `#[path]`). It uses only `std` so both compilations agree.

/// Removes surrounding whitespace and control characters; `None` when nothing is left.
pub(crate) fn sanitize(value: &str) -> Option<String> {
    let cleaned: String =
        value.trim().chars().filter(|character| !character.is_control()).collect();
    if cleaned.is_empty() { None } else { Some(cleaned) }
}

/// The first candidate that survives [`sanitize`].
pub(crate) fn first_nonempty(candidates: &[Option<String>]) -> Option<String> {
    candidates.iter().flatten().find_map(|value| sanitize(value))
}

/// Formats Unix seconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
///
/// No calender crate is needed: the civil-from-days algorithm is Howard Hinnant's
/// public-domain algorithm.
pub(crate) fn format_epoch_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 { month_prime + 3 } else { month_prime - 9 };
    let year = year + if month <= 2 { 1 } else { 0 };
    (year, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_zero_and_known_timestamps_format_as_utc() {
        assert_eq!(format_epoch_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_epoch_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap day and a year boundary.
        assert_eq!(format_epoch_utc(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_epoch_utc(1_735_689_599), "2024-12-31T23:59:59Z");
        assert_eq!(format_epoch_utc(1_735_689_600), "2025-01-01T00:00:00Z");
    }

    #[test]
    fn sanitize_strips_control_characters_and_empty_values() {
        assert_eq!(sanitize("  abc\n"), Some("abc".to_owned()));
        assert_eq!(sanitize("\u{1b}[31mred\n"), Some("[31mred".to_owned()));
        assert_eq!(sanitize(" \r\n\t "), None);
        assert_eq!(
            first_nonempty(&[None, Some(String::new()), Some("x".into())]),
            Some("x".into())
        );
    }
}
