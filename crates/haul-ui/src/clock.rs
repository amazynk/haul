//! Local wall-clock times for "pause until" and deadlines, as Unix seconds.

use chrono::{DateTime, Datelike, Days, Local, NaiveTime, TimeZone, Timelike, Weekday};

use crate::i18n::tr;

pub(crate) fn now() -> DateTime<Local> {
    Local::now()
}

pub(crate) fn unix<Tz: TimeZone>(t: &DateTime<Tz>) -> u64 {
    u64::try_from(t.timestamp()).unwrap_or_default()
}

/// `hour:minute` on `day` (0 today, 1 tomorrow).
pub(crate) fn at<Tz: TimeZone>(now: &DateTime<Tz>, day: u32, hour: u32, minute: u32) -> Option<u64> {
    let date = now.date_naive().checked_add_days(Days::new(day.into()))?;
    let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let local = now.timezone().from_local_datetime(&date.and_time(time)).earliest()?;
    u64::try_from(local.timestamp()).ok()
}

/// The next time the clock shows `hour:minute`.
pub(crate) fn next<Tz: TimeZone>(now: &DateTime<Tz>, hour: u32, minute: u32) -> Option<u64> {
    match at(now, 0, hour, minute) {
        Some(today) if today > unix(now) => Some(today),
        _ => at(now, 1, hour, minute),
    }
}

/// "23:00", "08:00 tomorrow", "Fri 18:00".
pub(crate) fn describe<Tz: TimeZone>(now: &DateTime<Tz>, unix_secs: u64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let Some(t) = local(now, unix_secs) else { return String::new() };
    let hm = t.format("%H:%M").to_string();
    match (t.date_naive() - now.date_naive()).num_days() {
        0 => hm,
        1 => tr!("{} tomorrow", hm),
        2..7 => format!("{} {hm}", weekday(t.weekday())),
        _ => tr!("{0} {1} {2}", t.day(), month(t.month()), hm),
    }
}

fn weekday(day: Weekday) -> String {
    match day {
        Weekday::Mon => tr!("Mon"),
        Weekday::Tue => tr!("Tue"),
        Weekday::Wed => tr!("Wed"),
        Weekday::Thu => tr!("Thu"),
        Weekday::Fri => tr!("Fri"),
        Weekday::Sat => tr!("Sat"),
        Weekday::Sun => tr!("Sun"),
    }
}

fn month(number: u32) -> String {
    match number {
        1 => tr!("Jan"),
        2 => tr!("Feb"),
        3 => tr!("Mar"),
        4 => tr!("Apr"),
        5 => tr!("May"),
        6 => tr!("Jun"),
        7 => tr!("Jul"),
        8 => tr!("Aug"),
        9 => tr!("Sep"),
        10 => tr!("Oct"),
        11 => tr!("Nov"),
        _ => tr!("Dec"),
    }
}

/// Just the clock time, "14:03".
pub(crate) fn clock<Tz: TimeZone>(now: &DateTime<Tz>, unix_secs: u64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    local(now, unix_secs).map_or_default(|t| t.format("%H:%M").to_string())
}

/// Where a deadline picker starts as (day, hour, minute): the deadline, or tomorrow 08:00.
pub(crate) fn picker_start<Tz: TimeZone>(now: &DateTime<Tz>, deadline: Option<u64>) -> (i32, i32, i32) {
    let Some(t) = deadline.and_then(|d| local(now, d)) else { return (1, 8, 0) };
    let day = (t.date_naive() - now.date_naive()).num_days().clamp(0, 1);
    let minute = t.minute() / 15 * 15;
    (
        i32::try_from(day).unwrap_or(1),
        i32::try_from(t.hour()).unwrap_or(8),
        i32::try_from(minute).unwrap_or(0),
    )
}

fn local<Tz: TimeZone>(now: &DateTime<Tz>, unix_secs: u64) -> Option<DateTime<Tz>> {
    let utc = DateTime::from_timestamp(i64::try_from(unix_secs).ok()?, 0)?;
    Some(utc.with_timezone(&now.timezone()))
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    fn wednesday_2114() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-11-11T21:14:00+01:00").unwrap()
    }

    #[test]
    fn next_rolls_over() {
        let now = wednesday_2114();
        let tonight = next(&now, 23, 0).unwrap();
        assert_eq!(tonight - unix(&now), 106 * 60);
        let morning = next(&now, 8, 0).unwrap();
        assert_eq!(describe(&now, morning), "08:00 tomorrow");
        assert_eq!(describe(&now, tonight), "23:00");
        assert_eq!(describe(&now, at(&now, 2, 18, 0).unwrap()), "Fri 18:00");
        assert_eq!(clock(&now, tonight), "23:00");
    }

    #[test]
    fn picker_starts_at_deadline() {
        let now = wednesday_2114();
        assert_eq!(picker_start(&now, None), (1, 8, 0));
        assert_eq!(picker_start(&now, at(&now, 0, 23, 40)), (0, 23, 30));
        assert_eq!(picker_start(&now, at(&now, 1, 9, 15)), (1, 9, 15));
    }
}
