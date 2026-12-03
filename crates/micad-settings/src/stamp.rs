//! The wall clock and every text form of a time that leaves micad or
//! mica-apid: RFC 3339 stamps, the HTTP `DATE` header and the support
//! archive's name. All times are UTC; no time zone is ever consulted.
//!
//! Each format lives here once, so the bytes on a wire are pinned by this
//! module's tests rather than by each call site.

use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

/// An instant, always in UTC.
pub type Instant = OffsetDateTime;

/// A span between two instants.
pub type Span = time::Duration;

/// Now, from the system clock.
#[must_use]
pub fn now() -> Instant {
    OffsetDateTime::now_utc()
}

/// The instant `seconds` after the Unix epoch, or `None` out of range.
#[must_use]
pub fn from_unix(seconds: i64) -> Option<Instant> {
    OffsetDateTime::from_unix_timestamp(seconds).ok()
}

/// Whole seconds since the Unix epoch.
#[must_use]
pub fn unix(at: Instant) -> i64 {
    at.unix_timestamp()
}

/// Microseconds since the Unix epoch.
#[must_use]
pub fn unix_micros(at: Instant) -> i64 {
    i64::try_from(at.unix_timestamp_nanos().div_euclid(1_000)).unwrap_or(i64::MAX)
}

/// RFC 3339 in whole seconds with `Z`, the fraction truncated:
/// `2026-11-17T14:04:18Z`.
#[must_use]
pub fn rfc3339_secs(at: Instant) -> String {
    utc(at)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
        ))
        .unwrap_or_default()
}

/// RFC 3339 with exactly three fraction digits, truncated, and `Z`:
/// `2026-11-17T14:04:18.403Z`.
#[must_use]
pub fn rfc3339_millis(at: Instant) -> String {
    utc(at)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}

/// The HTTP date (RFC 9110's IMF-fixdate, after RFC 1123):
/// `Tue, 17 Nov 2026 14:04:18 GMT`.
#[must_use]
pub fn http_date(at: Instant) -> String {
    utc(at)
        .format(format_description!(
            "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
        ))
        .unwrap_or_default()
}

/// The basic ISO 8601 form a file name carries: `20261117T140418Z`.
#[must_use]
pub fn basic(at: Instant) -> String {
    utc(at)
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .unwrap_or_default()
}

/// The clock face `HH:MM` of `at`.
#[must_use]
pub fn clock_face(at: Instant) -> String {
    utc(at)
        .format(format_description!("[hour]:[minute]"))
        .unwrap_or_default()
}

/// An RFC 3339 time with any offset, as the instant it names; `None` when
/// the text is not RFC 3339.
#[must_use]
pub fn parse_rfc3339(text: &str) -> Option<Instant> {
    OffsetDateTime::parse(text, &Rfc3339).ok().map(utc)
}

/// Whole seconds in `span`, toward zero.
#[must_use]
pub fn whole_seconds(span: Span) -> i64 {
    span.whole_seconds()
}

/// `at` on the UTC calendar.
pub(crate) fn utc(at: Instant) -> Instant {
    at.to_offset(UtcOffset::UTC)
}

#[cfg(test)]
mod tests;
