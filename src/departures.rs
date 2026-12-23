//! Timetable + realtime -> the departure list in BACKEND.md.

use serde::Serialize;

use crate::gtfs::Scheduled;
use crate::realtime::{Position, Realtime};

#[derive(Debug, Serialize, PartialEq)]
pub struct Departure {
    pub trip_id: String,
    pub route: String,
    pub headsign: String,
    pub scheduled: i64,
    pub expected: Option<i64>,
    pub cancelled: bool,
}

#[derive(Clone, Debug)]
pub struct Rules {
    /// How far ahead to list departures.
    pub horizon: i64,
    /// Timetabled this long ago is still listed if realtime says it's coming.
    pub late_window: i64,
    /// A departure stays listed this long after its time.
    pub grace: i64,
    /// Feed header older than this: send no `expected` at all.
    pub feed_max_age: i64,
    /// A trip whose own update is older than this isn't live (leftovers, early assignments).
    pub trip_max_age: i64,
    pub max_results: usize,
}

impl Default for Rules {
    fn default() -> Self {
        Rules { horizon: 3 * 3600, late_window: 30 * 60, grace: 60, feed_max_age: 120, trip_max_age: 600, max_results: 60 }
    }
}

impl Rules {
    /// The timetable window to look up.
    pub fn window(&self, now: i64) -> (i64, i64) {
        (now - self.late_window, now + self.horizon)
    }
}

pub fn merge(scheduled: Vec<Scheduled<'_>>, rt: Option<&Realtime>, now: i64, rules: &Rules) -> Vec<Departure> {
    let feed_fresh = rt.is_some_and(|r| now - r.header_ts <= rules.feed_max_age);
    let mut out: Vec<Departure> = scheduled
        .into_iter()
        .filter_map(|s| {
            let mut cancelled = false;
            let mut expected = None;
            if let Some(t) = rt.and_then(|r| r.trip(s.trip_id, s.date)) {
                let live = feed_fresh && t.updated.is_some_and(|u| now - u <= rules.trip_max_age);
                if t.cancelled {
                    cancelled = true;
                } else {
                    // AT reports where the vehicle is now: an earlier stop's delay carries forward,
                    // a later stop means it has already been here.
                    let (time, delay) = match t.position(s.seq) {
                        Position::Gone => return None,
                        Position::At(u) if u.skipped => {
                            cancelled = true;
                            (None, None)
                        }
                        Position::At(u) => (u.time, u.delay),
                        Position::Before(u) => (None, u.and_then(|u| u.delay).or(t.delay)),
                    };
                    if live && !cancelled {
                        expected = time.or(delay.map(|d| s.epoch + d));
                    }
                }
            }
            if expected.unwrap_or(s.epoch) < now - rules.grace {
                return None;
            }
            Some(Departure {
                trip_id: s.trip_id.to_string(),
                route: s.route.to_string(),
                headsign: s.headsign.to_string(),
                scheduled: s.epoch,
                expected,
                cancelled,
            })
        })
        .collect();
    out.sort_by_key(|d| (d.expected.unwrap_or(d.scheduled), d.scheduled));
    out.truncate(rules.max_results);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::tests::rt;
    use crate::realtime::{RtTrip, StopUpdate};
    use chrono::NaiveDate;

    const NOW: i64 = 1_800_000_000;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()
    }
    fn sched(trip_id: &'static str, epoch: i64, seq: u32) -> Scheduled<'static> {
        Scheduled { trip_id, route: "25B", headsign: "CITY", date: date(), epoch, seq }
    }
    fn trip(seq: u32, time: Option<i64>, delay: Option<i64>) -> RtTrip {
        RtTrip {
            start_date: Some(date()),
            cancelled: false,
            updated: Some(NOW - 20),
            delay: None,
            stops: vec![StopUpdate { seq, time, delay, skipped: false }],
        }
    }
    fn run(s: Vec<Scheduled<'static>>, r: &Realtime) -> Vec<(&'static str, Option<i64>, bool)> {
        let ids: Vec<&'static str> = s.iter().map(|s| s.trip_id).collect();
        merge(s, Some(r), NOW, &Rules::default())
            .into_iter()
            .map(|d| (*ids.iter().find(|i| **i == d.trip_id).unwrap(), d.expected, d.cancelled))
            .collect()
    }

    #[test]
    fn delay_from_earlier_stop_carries_forward() {
        let r = rt(NOW - 10, vec![("A", trip(3, Some(NOW - 100), Some(90)))]);
        assert_eq!(run(vec![sched("A", NOW + 600, 10)], &r), [("A", Some(NOW + 690), false)]);
    }

    #[test]
    fn update_for_this_stop_uses_its_time() {
        let r = rt(NOW - 10, vec![("A", trip(10, Some(NOW + 45), Some(30)))]);
        assert_eq!(run(vec![sched("A", NOW + 15, 10)], &r), [("A", Some(NOW + 45), false)]);
    }

    #[test]
    fn past_this_stop_is_dropped() {
        let r = rt(NOW - 10, vec![("A", trip(11, None, Some(600)))]);
        assert!(run(vec![sched("A", NOW + 300, 10)], &r).is_empty());
    }

    #[test]
    fn stale_feed_drops_expected_but_keeps_departure() {
        let r = rt(NOW - 180, vec![("A", trip(3, None, Some(90)))]);
        assert_eq!(run(vec![sched("A", NOW + 600, 10)], &r), [("A", None, false)]);
    }

    #[test]
    fn old_trip_update_is_not_live() {
        // e.g. a vehicle assigned hours before departure: delay 0, timestamp from this morning
        let mut t = trip(1, Some(NOW + 600), Some(0));
        t.updated = Some(NOW - 5 * 3600);
        let r = rt(NOW - 10, vec![("A", t)]);
        assert_eq!(run(vec![sched("A", NOW + 900, 4)], &r), [("A", None, false)]);
    }

    #[test]
    fn cancelled_and_skipped_kept_and_flagged() {
        let mut c = trip(1, None, None);
        c.cancelled = true;
        c.stops.clear();
        let mut s = trip(10, None, None);
        s.stops[0].skipped = true;
        let r = rt(NOW - 10, vec![("C", c), ("S", s)]);
        let got = run(vec![sched("C", NOW + 60, 10), sched("S", NOW + 120, 10)], &r);
        assert_eq!(got, [("C", None, true), ("S", None, true)]);
    }

    #[test]
    fn late_bus_kept_only_if_realtime_says_so() {
        let r = rt(NOW - 10, vec![("LATE", trip(5, None, Some(1500)))]);
        let got = run(vec![sched("LATE", NOW - 1200, 9), sched("GONE", NOW - 1200, 9), sched("NOW", NOW - 30, 1)], &r);
        assert_eq!(got, [("NOW", None, false), ("LATE", Some(NOW + 300), false)]);
    }

    #[test]
    fn falls_back_to_trip_delay_and_matches_service_day() {
        let mut t = trip(1, None, None);
        t.stops.clear();
        t.delay = Some(-60);
        let mut other_day = trip(1, None, Some(999));
        other_day.start_date = date().succ_opt();
        let r = rt(NOW - 10, vec![("A", t), ("B", other_day)]);
        let got = run(vec![sched("A", NOW + 600, 3), sched("B", NOW + 700, 3)], &r);
        assert_eq!(got, [("A", Some(NOW + 540), false), ("B", None, false)]);
    }

    #[test]
    fn sorted_by_expected_and_capped() {
        let r = rt(NOW - 10, vec![("A", trip(1, None, Some(400)))]);
        let mut s = vec![sched("A", NOW + 100, 2), sched("B", NOW + 300, 2)];
        let got = run(s.clone(), &r);
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), ["B", "A"]);
        s = (0..100).map(|i| sched("B", NOW + i, 1)).collect();
        assert_eq!(merge(s, None, NOW, &Rules::default()).len(), 60);
    }
}
