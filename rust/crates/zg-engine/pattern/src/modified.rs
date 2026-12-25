//! Modification time filters shared by indexed queries and embedded ripgrep.

use std::{path::Path, time::UNIX_EPOCH};

use chrono::{DateTime, Datelike, NaiveDate};
use jiff::{civil::Date, tz::TimeZone};

/// Parses epoch milliseconds, local `YYYY-MM-DD`, or RFC 3339 timestamps.
///
/// # Errors
///
/// Returns an error for invalid timestamps or a date without a unique local midnight.
pub fn parse_modified_time(value: &str) -> Result<u64, String> {
    const INVALID: &str = "requires epoch milliseconds or a parseable date";

    if value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().map_err(|_| INVALID.to_owned());
    }
    let millis = if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        // Only a date without an offset needs the system time zone.
        let zone = TimeZone::try_system().map_err(|_| INVALID)?;
        local_midnight(date, &zone).ok_or(INVALID)?
    } else {
        DateTime::parse_from_rfc3339(value)
            .map_err(|_| INVALID)?
            .timestamp_millis()
    };
    u64::try_from(millis).map_err(|_| INVALID.to_owned())
}

fn local_midnight(date: NaiveDate, zone: &TimeZone) -> Option<i64> {
    let date = Date::new(
        date.year().try_into().ok()?,
        date.month().try_into().ok()?,
        date.day().try_into().ok()?,
    )
    .ok()?;
    let midnight = zone.to_ambiguous_timestamp(date.at(0, 0, 0, 0));
    Some(midnight.unambiguous().ok()?.as_millisecond())
}

/// Modification filters are inclusive. Avoid a stat when neither bound is present.
#[must_use]
pub fn in_modified_range(path: &Path, after: Option<u64>, before: Option<u64>) -> bool {
    if after.is_none() && before.is_none() {
        return true;
    }
    modified_epoch_ms(path).is_some_and(|time| {
        after.is_none_or(|min| time >= min) && before.is_none_or(|max| time <= max)
    })
}

/// Returns the file's modification time in milliseconds since the Unix epoch.
#[must_use]
pub fn modified_epoch_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_keep_explicit_offsets_and_millisecond_precision() {
        for value in ["1704067200123", "2024-01-01T08:00:00.123456+08:00"] {
            assert_eq!(
                parse_modified_time(value).expect("timestamp"),
                1_704_067_200_123
            );
        }
        for invalid in ["2024-01-01T08:00Z", "1969-12-31T23:59:59.9999Z"] {
            assert!(parse_modified_time(invalid).is_err());
        }
    }

    #[test]
    fn local_dates_require_a_unique_midnight() {
        // Move clocks forward at midnight and back at 01:00.
        let zone = TimeZone::posix("EST5EDT,M3.2.0/0,M11.1.0/1").expect("zone");
        let midnight = |month, day| {
            let date = NaiveDate::from_ymd_opt(2024, month, day).expect("date");
            local_midnight(date, &zone)
        };
        assert_eq!(midnight(1, 1), Some(1_704_085_200_000));
        assert_eq!(midnight(3, 10), None);
        assert_eq!(midnight(11, 3), None);
    }

    #[test]
    fn modification_bounds_are_inclusive_and_optional() {
        let file = tempfile::NamedTempFile::new().expect("file");
        let path = file.path();
        let time = modified_epoch_ms(path).expect("mtime");
        assert!(in_modified_range(path, Some(time), Some(time)));
        assert!(!in_modified_range(path, Some(time + 1), None));
        assert!(!in_modified_range(path, None, Some(time - 1)));
        let missing = path.join("missing");
        assert!(in_modified_range(&missing, None, None));
        assert!(!in_modified_range(&missing, Some(0), None));
    }
}
