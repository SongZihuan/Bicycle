//! Wall-clock timestamps shared by the router and the workers.
//!
//! Monotonic timing (timeouts, token rates) stays on [`std::time::Instant`];
//! jiff is used for civil time, Unix timestamps and their conversions.

use jiff::Timestamp;

/// Current wall-clock time.
pub fn now() -> Timestamp {
    Timestamp::now()
}

/// Seconds since the Unix epoch (0 if the clock is before it).
pub fn now_unix() -> u64 {
    now().as_second().max(0) as u64
}

/// Milliseconds since the Unix epoch.
pub fn now_unix_ms() -> i64 {
    now().as_millisecond()
}

/// Nanoseconds since the Unix epoch.
pub fn now_unix_nanos() -> u128 {
    now().as_nanosecond().max(0) as u128
}

/// RFC 3339 rendering of a Unix timestamp, for logs and UI.
pub fn rfc3339(unix_secs: u64) -> String {
    Timestamp::from_second(unix_secs as i64)
        .map(|timestamp| timestamp.to_string())
        .unwrap_or_else(|_| unix_secs.to_string())
}

/// Parse an RFC 3339 timestamp into Unix seconds.
pub fn parse_rfc3339(text: &str) -> Option<u64> {
    text.parse::<Timestamp>()
        .ok()
        .map(|timestamp| timestamp.as_second().max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_is_after_2020() {
        // 2020-01-01T00:00:00Z; guards against unit mix-ups.
        assert!(now_unix() > 1_577_836_800);
        assert!(now_unix_ms() > 1_577_836_800_000);
        assert!(now_unix_nanos() > 1_577_836_800_000_000_000);
    }

    #[test]
    fn rfc3339_roundtrips() {
        let unix = 1_700_000_000;
        assert_eq!(rfc3339(unix), "2023-11-14T22:13:20Z");
        assert_eq!(parse_rfc3339(&rfc3339(unix)), Some(unix));
        assert_eq!(parse_rfc3339("not a time"), None);
    }

    #[test]
    fn negative_timestamps_clamp_to_zero() {
        // Timestamp supports pre-epoch instants; the u64 helpers do not.
        let past = Timestamp::from_second(-10).unwrap();
        assert_eq!(past.as_second().max(0) as u64, 0);
    }
}
