//! Durations and timestamps as the broker reads and writes them.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};

/// Parses a non-negative duration such as `30m`, `2h`, `1h 30m` or `PT2H`.
pub(super) fn parse_duration(raw: &str) -> Result<Duration, String> {
    let signed: SignedDuration = raw
        .trim()
        .parse()
        .map_err(|error| format!("invalid duration {raw:?}: {error}"))?;
    Duration::try_from(signed).map_err(|_negative| format!("duration {raw:?} is negative"))
}

/// Adds a duration to a timestamp, saturating at the largest timestamp.
pub(super) fn add(at: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration)
        .ok()
        .and_then(|duration| at.checked_add(duration).ok())
        .unwrap_or(Timestamp::MAX)
}

/// Converts Nomad's nanoseconds since the epoch.
pub(super) fn from_nanos(nanos: i64) -> Timestamp {
    Timestamp::from_nanosecond(i128::from(nanos)).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// Whole seconds from `now` until `at`, zero when `at` has passed.
pub(super) fn seconds_until(now: Timestamp, at: Timestamp) -> u64 {
    let seconds = at.duration_since(now).as_secs();
    u64::try_from(seconds).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_friendly_and_iso_durations() {
        assert_eq!(parse_duration("30m"), Ok(Duration::from_mins(30)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_hours(2)));
        assert_eq!(parse_duration("1h 30m"), Ok(Duration::from_mins(90)));
        assert_eq!(parse_duration("PT2H"), Ok(Duration::from_hours(2)));
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        parse_duration("soon").unwrap_err();
        parse_duration("-5m").unwrap_err();
    }

    #[test]
    fn counts_seconds_left() {
        let now: Timestamp = "2026-01-01T10:00:00Z".parse().unwrap();
        assert_eq!(seconds_until(now, add(now, Duration::from_secs(90))), 90);
        assert_eq!(
            seconds_until(add(now, Duration::from_secs(90)), now),
            0,
            "the past is zero"
        );
    }

    #[test]
    fn converts_nomad_nanoseconds() {
        let at = from_nanos(1_797_685_875_607_892_500);
        assert_eq!(at.as_second(), 1_797_685_875);
    }
}
