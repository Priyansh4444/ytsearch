//! The timestamp parsers behind video metadata, written in Blood (`blood/time`).

unsafe extern "C" {
    fn ytsearch_time_rfc3339_seconds(text: *const u8, len: usize, out: *mut i64) -> bool;
    fn ytsearch_time_duration_ms(text: *const u8, len: usize, out: *mut u32) -> bool;
}

/// Parses an RFC 3339 date-time into whole Unix seconds.
///
/// Fractional seconds are accepted and truncated because the search schema stores seconds.
#[must_use]
pub fn parse_rfc3339_timestamp(value: &str) -> Option<i64> {
    let mut seconds = 0;
    // SAFETY: `value` is readable for its length, `seconds` is exclusive, and the
    // callee keeps neither pointer. A trap inside Blood returns false.
    let parsed =
        unsafe { ytsearch_time_rfc3339_seconds(value.as_ptr(), value.len(), &raw mut seconds) };
    parsed.then_some(seconds)
}

/// Parses YouTube's ISO-8601 `PT#H#M#S` video duration into milliseconds.
#[must_use]
pub fn parse_duration_ms(value: &str) -> Option<u32> {
    let mut millis = 0;
    // SAFETY: as in `parse_rfc3339_timestamp`.
    let parsed = unsafe { ytsearch_time_duration_ms(value.as_ptr(), value.len(), &raw mut millis) };
    parsed.then_some(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_utc_offsets_and_fractional_seconds() {
        assert_eq!(parse_rfc3339_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_timestamp("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(
            parse_rfc3339_timestamp("2024-02-29T12:34:56.789Z"),
            Some(1_709_210_096)
        );
        assert_eq!(
            parse_rfc3339_timestamp("1970-01-01T01:00:00+01:00"),
            Some(0)
        );
        assert_eq!(
            parse_rfc3339_timestamp("1969-12-31T19:00:00-05:00"),
            Some(0)
        );
    }

    #[test]
    fn rejects_invalid_rfc3339_values() {
        for value in [
            "",
            "2024-02-30T00:00:00Z",
            "2023-02-29T00:00:00Z",
            "2024-01-01T24:00:00Z",
            "2024-01-01T00:60:00Z",
            "2024-01-01T00:00:60Z",
            "2024-01-01T00:00:00",
            "2024-01-01T00:00:00+24:00",
        ] {
            assert_eq!(parse_rfc3339_timestamp(value), None, "accepted {value}");
        }
    }

    #[test]
    fn parses_youtube_durations() {
        assert_eq!(parse_duration_ms("PT1H2M3S"), Some(3_723_000));
        assert_eq!(parse_duration_ms("PT4M5S"), Some(245_000));
        assert_eq!(parse_duration_ms("PT30S"), Some(30_000));
        assert_eq!(parse_duration_ms("PT0S"), Some(0));
    }

    #[test]
    fn rejects_invalid_or_overflowing_durations() {
        for value in ["", "PT", "P1D", "PT1S2M", "PT1M2M", "PT1.5S", "PT4294968S"] {
            assert_eq!(parse_duration_ms(value), None, "accepted {value}");
        }
    }
}
