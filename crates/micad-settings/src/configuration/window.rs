//! Maintenance windows: when an install may start.

use crate::stamp::{self, Instant, Span};

use super::*;

impl MaintenanceWindow {
    /// Whether `now` (UTC) falls inside this window.
    ///
    /// A window opens on each day it names; one whose end is at or before its
    /// start continues into the next day.
    pub fn contains(&self, now: Instant) -> bool {
        // Validation ran at load; an unparseable window here (impossible via
        // `load_updates`) simply never matches, which is the closed side.
        let (Some(start), Some(span)) = (minutes_of_day(&self.start), self.span()) else {
            return false;
        };
        let now_week = minutes_of_week(now);
        self.days
            .iter()
            .filter_map(|day| day_index(day))
            .any(|day| {
                let open = day * 1440 + start;
                (now_week + WEEK_MINUTES - open) % WEEK_MINUTES < span
            })
    }

    /// How many minutes the window stays open: 23:00-01:00 is two hours into
    /// the next day, and an equal start and end is a full 24 hours.
    pub(super) fn span(&self) -> Option<u32> {
        let start = minutes_of_day(&self.start)?;
        let end = minutes_of_day(&self.end)?;
        Some(if end > start {
            end - start
        } else {
            1440 - start + end
        })
    }
}

/// `HH:MM` → minutes since midnight, or `None` when it is not that.
pub(super) fn minutes_of_day(clock: &str) -> Option<u32> {
    let (hours, minutes) = clock.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: u32 = hours.parse().ok()?;
    let minutes: u32 = minutes.parse().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

/// The most recent occurrence of the clock face `clock` at or before `now`,
/// or `None` when the string is not `HH:MM`.
///
/// The one implementation of "when did today's check time last come round":
/// the driver anchors on it, and a caller that computed it itself would
/// eventually disagree with the document's own validation.
#[must_use]
pub fn last_crossing(clock: &str, now: Instant) -> Option<Instant> {
    let minutes = minutes_of_day(clock)?;
    let hour = u8::try_from(minutes / 60).ok()?;
    let minute = u8::try_from(minutes % 60).ok()?;
    let now = stamp::utc(now);
    let face = now.replace_time(time::Time::from_hms(hour, minute, 0).ok()?);
    Some(if face <= now {
        face
    } else {
        face - Span::days(1)
    })
}

/// `mon`..`sun` → 0..6, Monday first.
pub(super) fn day_index(day: &str) -> Option<u32> {
    Some(match day {
        "mon" => 0,
        "tue" => 1,
        "wed" => 2,
        "thu" => 3,
        "fri" => 4,
        "sat" => 5,
        "sun" => 6,
        _ => return None,
    })
}

/// Minutes into the UTC week (Monday 00:00 = 0) for `now`.
pub(super) fn minutes_of_week(now: Instant) -> u32 {
    let now = stamp::utc(now);
    u32::from(now.weekday().number_days_from_monday()) * 1440
        + u32::from(now.hour()) * 60
        + u32::from(now.minute())
}

pub(super) const WEEK_MINUTES: u32 = 7 * 1440;
