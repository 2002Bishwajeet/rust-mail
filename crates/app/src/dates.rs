//! Dates as the message list and the reader show them.

use std::time::SystemTime;

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

/// "18:00" today, "Dec 8" earlier this year, "Dec 8, 2025" before that.
pub(crate) fn short(date: SystemTime, now: SystemTime, zone: &TimeZone) -> String {
    let (Some(date), Some(now)) = (local(date, zone), local(now, zone)) else {
        return String::new();
    };
    let format = if date.date() == now.date() {
        "%H:%M"
    } else if date.year() == now.year() {
        "%b %-d"
    } else {
        "%b %-d, %Y"
    };
    date.strftime(format).to_string()
}

/// "Dec 8, 2025, 18:00".
pub(crate) fn full(date: SystemTime, zone: &TimeZone) -> String {
    local(date, zone)
        .map(|date| date.strftime("%b %-d, %Y, %H:%M").to_string())
        .unwrap_or_default()
}

fn local(time: SystemTime, zone: &TimeZone) -> Option<ZonedDateTime> {
    let timestamp = Timestamp::try_from(time).ok()?;
    Some(timestamp.to_zoned_datetime(zone.clone()))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use jiff::tz::Offset;

    use super::*;

    /// 10 December 2026, 18:00 UTC.
    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_796_925_600)
    }

    fn minutes_ago(minutes: u64) -> SystemTime {
        now() - Duration::from_secs(minutes * 60)
    }

    #[test]
    fn today_shows_the_time() {
        assert_eq!(short(minutes_ago(37), now(), &TimeZone::UTC), "17:23");
    }

    #[test]
    fn earlier_this_year_shows_month_and_day() {
        assert_eq!(short(minutes_ago(2 * 24 * 60), now(), &TimeZone::UTC), "Dec 8");
    }

    #[test]
    fn earlier_years_show_the_year() {
        assert_eq!(
            short(minutes_ago(400 * 24 * 60), now(), &TimeZone::UTC),
            "Nov 5, 2025"
        );
    }

    #[test]
    fn today_is_the_local_day() {
        let tokyo = TimeZone::fixed(Offset::constant(9));
        assert_eq!(short(minutes_ago(10 * 60), now(), &tokyo), "Dec 10");
    }

    #[test]
    fn the_full_date_has_the_year_and_time() {
        assert_eq!(full(now(), &TimeZone::UTC), "Dec 10, 2026, 18:00");
    }
}
