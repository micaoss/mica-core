//! The wall clock and every text form of a time that leaves micad or
//! mica-apid: RFC 3339 stamps, the HTTP `DATE` header and the support
//! archive's name. All times are UTC; no time zone is ever consulted.
//!
//! Each format lives here once, so the bytes on a wire are pinned by this
//! module's tests rather than by each call site.

use chrono::{DateTime, SecondsFormat, Utc};

/// An instant, always in UTC.
pub type Instant = DateTime<Utc>;

/// A span between two instants.
pub type Span = chrono::Duration;

/// Now, from the system clock.
#[must_use]
pub fn now() -> Instant {
    Utc::now()
}

/// The instant `seconds` after the Unix epoch, or `None` out of range.
#[must_use]
pub fn from_unix(seconds: i64) -> Option<Instant> {
    DateTime::from_timestamp(seconds, 0)
}

/// Whole seconds since the Unix epoch.
#[must_use]
pub fn unix(at: Instant) -> i64 {
    at.timestamp()
}

/// Microseconds since the Unix epoch.
#[must_use]
pub fn unix_micros(at: Instant) -> i64 {
    at.timestamp_micros()
}

/// RFC 3339 in whole seconds with `Z`, the fraction truncated:
/// `2026-11-17T14:04:18Z`.
#[must_use]
pub fn rfc3339_secs(at: Instant) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// RFC 3339 with exactly three fraction digits, truncated, and `Z`:
/// `2026-11-17T14:04:18.403Z`.
#[must_use]
pub fn rfc3339_millis(at: Instant) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The HTTP date (RFC 9110's IMF-fixdate, after RFC 1123):
/// `Tue, 17 Nov 2026 14:04:18 GMT`.
#[must_use]
pub fn http_date(at: Instant) -> String {
    at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// The basic ISO 8601 form a file name carries: `20261117T140418Z`.
#[must_use]
pub fn basic(at: Instant) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

/// The clock face `HH:MM` of `at`.
#[must_use]
pub fn clock_face(at: Instant) -> String {
    at.format("%H:%M").to_string()
}

/// An RFC 3339 time with any offset, as the instant it names; `None` when
/// the text is not RFC 3339.
#[must_use]
pub fn parse_rfc3339(text: &str) -> Option<Instant> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Whole seconds in `span`, toward zero.
#[must_use]
pub fn whole_seconds(span: Span) -> i64 {
    span.num_seconds()
}

#[cfg(test)]
mod tests;
