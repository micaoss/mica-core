//! Golden bytes for every time format on a wire. They were taken from the
//! chrono implementation and hold unchanged for the one that replaces it.

use super::*;

/// 2026-11-17T14:04:18Z, a Tuesday.
const TUESDAY: i64 = 1_794_924_258;

fn at(seconds: i64, nanos: i64) -> Instant {
    from_unix(seconds).expect("in range") + Span::nanoseconds(nanos)
}

/// Seconds and milliseconds are truncated, never rounded: 999 999 999 ns
/// is still second 18 and millisecond 999.
#[test]
fn rfc3339_stamps_truncate_to_the_second_and_the_millisecond() {
    for (nanos, millis) in [
        (0, "2026-11-17T14:04:18.000Z"),
        (1_000_000, "2026-11-17T14:04:18.001Z"),
        (400_000_000, "2026-11-17T14:04:18.400Z"),
        (999_999_999, "2026-11-17T14:04:18.999Z"),
    ] {
        let instant = at(TUESDAY, nanos);
        assert_eq!(rfc3339_secs(instant), "2026-11-17T14:04:18Z", "{nanos} ns");
        assert_eq!(rfc3339_millis(instant), millis, "{nanos} ns");
    }
}

/// The HTTP date and the file-name form ignore the fraction, and pad every
/// field.
#[test]
fn the_http_date_and_the_basic_form_are_fixed_width() {
    for nanos in [0, 999_999_999] {
        let instant = at(TUESDAY, nanos);
        assert_eq!(http_date(instant), "Tue, 17 Nov 2026 14:04:18 GMT");
        assert_eq!(basic(instant), "20261117T140418Z");
        assert_eq!(clock_face(instant), "14:04");
    }
    // 2027-01-05T03:07:09Z: one-digit day, month, hour, minute and second.
    let early = at(1_799_118_429, 0);
    assert_eq!(rfc3339_secs(early), "2027-01-05T03:07:09Z");
    assert_eq!(rfc3339_millis(early), "2027-01-05T03:07:09.000Z");
    assert_eq!(http_date(early), "Tue, 05 Jan 2027 03:07:09 GMT");
    assert_eq!(basic(early), "20270105T030709Z");
    assert_eq!(clock_face(early), "03:07");
}

/// English day and month names, whatever the process's locale.
#[test]
fn the_http_date_names_every_day_and_month_in_english() {
    let days: Vec<String> = (0..7)
        .map(|day| http_date(at(TUESDAY + day * 86_400, 0))[..3].to_string())
        .collect();
    assert_eq!(days, ["Tue", "Wed", "Thu", "Fri", "Sat", "Sun", "Mon"]);
    // The 15th of each month of 2027.
    let months: Vec<String> = (1..=12)
        .map(|month| {
            let instant = parse_rfc3339(&format!("2027-{month:02}-15T00:00:00Z")).unwrap();
            http_date(instant)[8..11].to_string()
        })
        .collect();
    assert_eq!(
        months,
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"
        ]
    );
}

#[test]
fn unix_seconds_and_microseconds_round_trip() {
    assert_eq!(rfc3339_secs(from_unix(0).unwrap()), "1970-01-01T00:00:00Z");
    // A boot time from /proc/stat's `btime`.
    assert_eq!(
        rfc3339_secs(from_unix(TUESDAY).unwrap()),
        "2026-11-17T14:04:18Z"
    );
    assert_eq!(unix(at(TUESDAY, 999_999_999)), TUESDAY);
    assert_eq!(
        unix_micros(at(TUESDAY, 400_000_999)),
        TUESDAY * 1_000_000 + 400_000
    );
    assert!(from_unix(i64::MAX).is_none());
}

/// RFC 3339 in any spelling our writers or a stored stamp use names the
/// same instant; text that is not RFC 3339 is refused.
#[test]
fn rfc3339_parses_every_spelling_and_refuses_the_rest() {
    let base = from_unix(TUESDAY).unwrap();
    for text in [
        "2026-11-17T14:04:18Z",
        "2026-11-17t14:04:18z",
        "2026-11-17 14:04:18Z",
        "2026-11-17T14:04:18+00:00",
        "2026-11-17T14:04:18-00:00",
        "2026-11-17T15:04:18+01:00",
        "2026-11-17T09:34:18-04:30",
    ] {
        assert_eq!(parse_rfc3339(text), Some(base), "{text}");
    }
    assert_eq!(
        parse_rfc3339("2026-11-17T14:04:18.403Z"),
        Some(at(TUESDAY, 403_000_000))
    );
    assert_eq!(
        parse_rfc3339("2026-11-17T14:04:18.999999999Z"),
        Some(at(TUESDAY, 999_999_999))
    );
    // Round trips of our own stamps.
    let stamped = at(TUESDAY, 400_000_000);
    assert_eq!(parse_rfc3339(&rfc3339_secs(stamped)), Some(base));
    assert_eq!(parse_rfc3339(&rfc3339_millis(stamped)), Some(stamped));
    // A leap second (`:60`) is no case here: no writer of ours produces one.
    for text in [
        "",
        "2026-11-17T14:04:18",
        "2026-11-17",
        "20261117T140418Z",
        "2026-11-17T14:04Z",
        "2026-13-17T14:04:18Z",
        "2026-02-30T14:04:18Z",
        "Tue, 17 Nov 2026 14:04:18 GMT",
        "unknown",
    ] {
        assert_eq!(parse_rfc3339(text), None, "{text:?}");
    }
}

#[test]
fn spans_count_whole_seconds_toward_zero() {
    let start = from_unix(TUESDAY).unwrap();
    assert_eq!(whole_seconds(at(TUESDAY, 1_999_999_999) - start), 1);
    assert_eq!(whole_seconds(start - at(TUESDAY, 1_500_000_000)), -1);
    assert_eq!(whole_seconds(Span::days(7)), 604_800);
    assert!(start + Span::seconds(1) > start);
}
