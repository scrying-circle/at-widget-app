//! Service days and GTFS clock times, in Auckland local time.

use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeZone};
use chrono_tz::Tz;

pub const TZ: Tz = chrono_tz::Pacific::Auckland;

/// Epoch seconds of "noon minus 12 h" on a service date. GTFS times are offsets from this,
/// which keeps them right on daylight-saving days (where local midnight is 23 or 25 h before noon).
pub fn service_day_base(date: NaiveDate) -> i64 {
    let noon = date.and_time(NaiveTime::from_hms_opt(12, 0, 0).unwrap());
    // NZ changes clocks at 2-3 am, so noon always exists exactly once.
    TZ.from_local_datetime(&noon).earliest().expect("noon exists").timestamp() - 12 * 3600
}

/// "HH:MM:SS" (hours may be 24+ for after-midnight trips) to seconds.
pub fn parse_gtfs_time(s: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(s).ok()?.trim();
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = match parts.next() {
        Some(x) => x.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() || m > 59 || sec > 59 || h > 200 {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

#[cfg(test)]
pub fn gtfs_time_to_epoch(date: NaiveDate, hms: &str) -> Option<i64> {
    Some(service_day_base(date) + parse_gtfs_time(hms.as_bytes())? as i64)
}

/// "YYYYMMDD"
pub fn parse_ymd(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    if s.len() != 8 {
        return None;
    }
    NaiveDate::from_ymd_opt(s[0..4].parse().ok()?, s[4..6].parse().ok()?, s[6..8].parse().ok()?)
}

pub fn local_date(epoch: i64) -> NaiveDate {
    DateTime::from_timestamp(epoch, 0).unwrap_or_default().with_timezone(&TZ).date_naive()
}

pub fn days_before(d: NaiveDate, n: u64) -> NaiveDate {
    d.checked_sub_days(Days::new(n)).unwrap_or(d)
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(epoch: i64) -> String {
        DateTime::from_timestamp(epoch, 0).unwrap().with_timezone(&TZ).format("%Y-%m-%d %H:%M %Z").to_string()
    }
    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn parses_times() {
        assert_eq!(parse_gtfs_time(b"06:08:00"), Some(6 * 3600 + 8 * 60));
        assert_eq!(parse_gtfs_time(b"24:10:00"), Some(24 * 3600 + 600));
        assert_eq!(parse_gtfs_time(b" 7:05:30 "), Some(7 * 3600 + 330));
        assert_eq!(parse_gtfs_time(b"07:05"), Some(7 * 3600 + 300));
        assert_eq!(parse_gtfs_time(b""), None);
        assert_eq!(parse_gtfs_time(b"ab:00:00"), None);
        assert_eq!(parse_gtfs_time(b"07:65:00"), None);
    }

    #[test]
    fn ordinary_day_and_after_midnight() {
        assert_eq!(local(gtfs_time_to_epoch(d(2026, 12, 24), "17:10:00").unwrap()), "2026-12-24 17:10 NZDT");
        // 24:10 belongs to the previous service date
        assert_eq!(local(gtfs_time_to_epoch(d(2026, 12, 24), "24:10:00").unwrap()), "2026-12-25 00:10 NZDT");
    }

    #[test]
    fn daylight_saving_days() {
        // DST ends Sun 4 Apr 2027 (03:00 NZDT -> 02:00 NZST): 25-hour day, times still land on the clock
        let end = d(2027, 4, 4);
        assert_eq!(local(gtfs_time_to_epoch(end, "12:00:00").unwrap()), "2027-04-04 12:00 NZST");
        assert_eq!(local(gtfs_time_to_epoch(end, "23:30:00").unwrap()), "2027-04-04 23:30 NZST");
        // DST starts Sun 27 Sep 2026 (02:00 NZST -> 03:00 NZDT)
        let start = d(2026, 9, 27);
        assert_eq!(local(gtfs_time_to_epoch(start, "12:00:00").unwrap()), "2026-09-27 12:00 NZDT");
        assert_eq!(local(gtfs_time_to_epoch(start, "08:15:00").unwrap()), "2026-09-27 08:15 NZDT");
    }

    #[test]
    fn ymd() {
        assert_eq!(parse_ymd("20261224"), Some(d(2026, 12, 24)));
        assert_eq!(parse_ymd("2026-12-24"), None);
    }
}
