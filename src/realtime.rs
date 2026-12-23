//! AT's realtime trip updates (GTFS-RT as JSON), reduced to what the departure merge needs.

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Deserializer};

use crate::time::parse_ymd;

/// What one stop_time_update says.
#[derive(Debug, Clone, PartialEq)]
pub struct StopUpdate {
    pub seq: u32,
    /// Predicted time at that stop (departure, else arrival).
    pub time: Option<i64>,
    pub delay: Option<i64>,
    pub skipped: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RtTrip {
    pub start_date: Option<NaiveDate>,
    pub cancelled: bool,
    /// When this trip's update was made. AT keeps old updates around (finished trips,
    /// assignments made hours before departure), so this is how we tell live from leftover.
    pub updated: Option<i64>,
    pub delay: Option<i64>,
    /// Sorted by `seq`.
    pub stops: Vec<StopUpdate>,
}

/// Where a trip is relative to a stop it serves.
#[derive(Debug, PartialEq)]
pub enum Position<'a> {
    /// Already past the stop.
    Gone,
    /// The latest update is for this stop.
    At(&'a StopUpdate),
    /// The latest update is for an earlier stop, or there is none.
    Before(Option<&'a StopUpdate>),
}

impl RtTrip {
    pub fn position(&self, seq: u32) -> Position<'_> {
        if self.stops.is_empty() {
            return Position::Before(None);
        }
        match self.stops.iter().rev().find(|u| u.seq <= seq) {
            None => Position::Gone,
            Some(u) if u.seq == seq => Position::At(u),
            Some(u) => Position::Before(Some(u)),
        }
    }
}

pub struct Realtime {
    /// Feed header timestamp: how old AT's data is.
    pub header_ts: i64,
    pub fetched_at: i64,
    trips: HashMap<Box<str>, Vec<RtTrip>>,
}

impl Realtime {
    pub fn trip(&self, trip_id: &str, date: NaiveDate) -> Option<&RtTrip> {
        self.trips.get(trip_id)?.iter().find(|t| t.start_date.is_none_or(|d| d == date))
    }
    pub fn len(&self) -> usize {
        self.trips.values().map(Vec::len).sum()
    }
}

// ---------------------------------------------------------------- JSON

#[derive(Deserialize)]
struct Envelope {
    response: Option<FeedMessage>,
}

#[derive(Deserialize)]
struct FeedMessage {
    header: Header,
    #[serde(default)]
    entity: Vec<Entity>,
}

#[derive(Deserialize)]
struct Header {
    #[serde(deserialize_with = "num")]
    timestamp: Option<f64>,
}

#[derive(Deserialize)]
struct Entity {
    #[serde(default)]
    is_deleted: bool,
    trip_update: Option<TripUpdate>,
}

#[derive(Deserialize)]
struct TripUpdate {
    trip: TripDescriptor,
    #[serde(default, deserialize_with = "one_or_many")]
    stop_time_update: Vec<StopTimeUpdate>,
    #[serde(default, deserialize_with = "num")]
    timestamp: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    delay: Option<f64>,
}

#[derive(Deserialize)]
struct TripDescriptor {
    trip_id: Option<String>,
    start_date: Option<String>,
    #[serde(default, deserialize_with = "relationship")]
    schedule_relationship: Option<String>,
}

#[derive(Deserialize)]
struct StopTimeUpdate {
    #[serde(default, deserialize_with = "num")]
    stop_sequence: Option<f64>,
    arrival: Option<Event>,
    departure: Option<Event>,
    #[serde(default, deserialize_with = "relationship")]
    schedule_relationship: Option<String>,
}

#[derive(Deserialize)]
struct Event {
    #[serde(default, deserialize_with = "num")]
    delay: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    time: Option<f64>,
}

/// AT sends a single object where GTFS-RT has an array; accept both.
fn one_or_many<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<StopTimeUpdate>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<StopTimeUpdate>),
        One(StopTimeUpdate),
        Null(()),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::Many(v) => v,
        OneOrMany::One(x) => vec![x],
        OneOrMany::Null(()) => vec![],
    })
}

/// Numbers sometimes arrive as strings (protobuf int64 rendered to JSON).
fn num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum N {
        F(f64),
        S(String),
        Null(()),
    }
    Ok(match N::deserialize(d)? {
        N::F(f) => Some(f),
        N::S(s) => s.trim().parse().ok(),
        N::Null(()) => None,
    })
}

/// Enum as a number (AT) or a name (other renderings), normalised to the name.
fn relationship<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum R {
        N(i64),
        S(String),
        Null(()),
    }
    Ok(match R::deserialize(d)? {
        // TripDescriptor: 0 SCHEDULED, 1 ADDED, 2 UNSCHEDULED, 3 CANCELED; StopTimeUpdate: 1 SKIPPED, 2 NO_DATA
        R::N(n) => Some(n.to_string()),
        R::S(s) => Some(s.to_ascii_uppercase()),
        R::Null(()) => None,
    })
}

pub fn parse(json: &[u8], fetched_at: i64) -> Result<Realtime> {
    let feed = match serde_json::from_slice::<Envelope>(json) {
        Ok(Envelope { response: Some(f) }) => f,
        _ => serde_json::from_slice::<FeedMessage>(json).context("not a trip update feed")?,
    };
    let header_ts = feed.header.timestamp.context("feed has no header timestamp")? as i64;
    let mut trips: HashMap<Box<str>, Vec<RtTrip>> = HashMap::new();
    for e in feed.entity {
        let Some(tu) = e.trip_update.filter(|_| !e.is_deleted) else { continue };
        let Some(trip_id) = tu.trip.trip_id.filter(|s| !s.is_empty()) else { continue };
        let rel = tu.trip.schedule_relationship.as_deref();
        let cancelled = matches!(rel, Some("3" | "CANCELED" | "CANCELLED"));
        let mut stops: Vec<StopUpdate> = tu
            .stop_time_update
            .into_iter()
            .filter_map(|u| {
                let seq = u.stop_sequence? as u32;
                let (dep, arr) = (u.departure.as_ref(), u.arrival.as_ref());
                let pick = |f: fn(&Event) -> Option<f64>| dep.and_then(f).or_else(|| arr.and_then(f)).map(|x| x as i64);
                Some(StopUpdate {
                    seq,
                    time: pick(|e| e.time),
                    delay: pick(|e| e.delay),
                    skipped: matches!(u.schedule_relationship.as_deref(), Some("1" | "SKIPPED")),
                })
            })
            .collect();
        stops.sort_by_key(|u| u.seq);
        trips.entry(trip_id.into()).or_default().push(RtTrip {
            start_date: tu.trip.start_date.as_deref().and_then(parse_ymd),
            cancelled,
            updated: tu.timestamp.map(|t| t as i64),
            delay: tu.delay.map(|d| d as i64),
            stops,
        });
    }
    Ok(Realtime { header_ts, fetched_at, trips })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn rt(header_ts: i64, trips: Vec<(&str, RtTrip)>) -> Realtime {
        let mut map: HashMap<Box<str>, Vec<RtTrip>> = HashMap::new();
        for (id, t) in trips {
            map.entry(id.into()).or_default().push(t);
        }
        Realtime { header_ts, fetched_at: header_ts, trips: map }
    }

    // Shapes copied from AT's live feed (Dec 2026), trimmed.
    const SAMPLE: &str = r#"{"status":"OK","response":{"header":{"timestamp":1798062366.033,"gtfs_realtime_version":"1.0","incrementality":0},"entity":[
      {"id":"c","trip_update":{"trip":{"trip_id":"C","start_time":"17:10:00","start_date":"20261224","schedule_relationship":3,"route_id":"HMB-209","direction_id":1},"timestamp":1798006751,"delay":0},"is_deleted":false},
      {"id":"a","trip_update":{"trip":{"trip_id":"A","start_time":"09:41:00","start_date":"20261224","schedule_relationship":0,"route_id":"S-C-201"},
        "stop_time_update":{"stop_sequence":19,"departure":{"delay":-17,"time":1798062343,"uncertainty":0},"stop_id":"9227-c9ab5758","schedule_relationship":0},
        "vehicle":{"id":"59580"},"timestamp":1798062343,"delay":-33},"is_deleted":false},
      {"id":"b","trip_update":{"trip":{"trip_id":"B","start_date":"20261224","schedule_relationship":"SCHEDULED"},
        "stop_time_update":[{"stop_sequence":"7","arrival":{"delay":120}},{"stop_sequence":5,"arrival":{"time":"1798062000"},"departure":{"delay":60}},{"stop_sequence":9,"schedule_relationship":"SKIPPED"}],
        "timestamp":"1798062300"},"is_deleted":false},
      {"id":"d","trip_update":{"trip":{"trip_id":"D"},"timestamp":1},"is_deleted":true},
      {"id":"v","vehicle":{"position":{}}}
    ]},"error":null}"#;

    #[test]
    fn parses_at_feed() {
        let r = parse(SAMPLE.as_bytes(), 0).unwrap();
        assert_eq!(r.header_ts, 1798062366);
        assert_eq!(r.len(), 3, "deleted and vehicle-only entities skipped");
        let day = parse_ymd("20261224").unwrap();

        let c = r.trip("C", day).unwrap();
        assert!(c.cancelled && c.stops.is_empty());

        let a = r.trip("A", day).unwrap();
        assert_eq!((a.updated, a.delay), (Some(1798062343), Some(-33)));
        assert_eq!(a.stops, [StopUpdate { seq: 19, time: Some(1798062343), delay: Some(-17), skipped: false }]);
        assert!(r.trip("A", day.succ_opt().unwrap()).is_none(), "other service day");

        let b = r.trip("B", day).unwrap();
        assert!(!b.cancelled);
        assert_eq!(b.stops.iter().map(|u| u.seq).collect::<Vec<_>>(), [5, 7, 9]);
        assert_eq!((b.stops[0].time, b.stops[0].delay), (Some(1798062000), Some(60)), "departure fields first, then arrival");
        assert!(b.stops[2].skipped);
    }

    #[test]
    fn position_relative_to_stop() {
        let u = |seq| StopUpdate { seq, time: None, delay: Some(0), skipped: false };
        let t = RtTrip { start_date: None, cancelled: false, updated: None, delay: None, stops: vec![u(5), u(9)] };
        assert_eq!(t.position(3), Position::Gone);
        assert_eq!(t.position(5), Position::At(&t.stops[0]));
        assert_eq!(t.position(7), Position::Before(Some(&t.stops[0])));
        assert_eq!(t.position(12), Position::Before(Some(&t.stops[1])));
        let empty = RtTrip { stops: vec![], ..t.clone() };
        assert_eq!(empty.position(1), Position::Before(None));
    }

    #[test]
    fn bare_feed_message_and_garbage() {
        assert!(parse(br#"{"header":{"timestamp":5},"entity":[]}"#, 0).is_ok());
        assert!(parse(b"<html>", 0).is_err());
        assert!(parse(br#"{"status":"Error","response":null,"error":"x"}"#, 0).is_err());
    }
}
