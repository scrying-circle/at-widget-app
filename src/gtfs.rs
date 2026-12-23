//! Static GTFS timetable: loaded from AT's zip into compact in-memory indexes.

use std::collections::HashMap;
use std::io::{Read, Seek};

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use chrono::{Datelike, NaiveDate};
use serde::Serialize;

use crate::time::{days_before, local_date, parse_gtfs_time, parse_ymd, service_day_base};

/// One stop time. 16 bytes; Auckland has ~1.2 M of them.
#[derive(Clone, Copy)]
struct StopTime {
    dep: u32, // seconds from the service day's noon-minus-12h
    trip: u32,
    headsign: u32,
    seq: u32,
}

struct Trip {
    id: Box<str>,
    route: u32,   // interned short name
    service: u32, // index into `services`
}

#[derive(Default)]
struct Service {
    days: u8, // bit 0 = Monday
    range: Option<(NaiveDate, NaiveDate)>,
}

#[derive(Serialize)]
pub struct ListedStop {
    pub code: Box<str>,
    pub name: Box<str>,
    pub lat: f64,
    pub lon: f64,
}

pub struct Timetable {
    pub version: String,
    /// Stop code -> stops whose times count for it (a station's code covers its platforms).
    codes: HashMap<Box<str>, Vec<u32>>,
    /// Times for stop `i` are `times[offsets[i]..offsets[i + 1]]`, sorted by `dep`.
    offsets: Vec<u32>,
    times: Vec<StopTime>,
    trips: Vec<Trip>,
    strings: Vec<Box<str>>,
    services: Vec<Service>,
    exceptions: HashMap<(u32, NaiveDate), bool>,
    /// Latest time in the feed, so we know how many earlier service days can still be running.
    max_dep: u32,
    pub stop_count: usize,
    pub stops_json: Bytes,
    pub stops_etag: String,
}

/// A timetabled departure from a stop.
#[derive(Debug, Clone, PartialEq)]
pub struct Scheduled<'a> {
    pub trip_id: &'a str,
    pub route: &'a str,
    pub headsign: &'a str,
    pub date: NaiveDate,
    pub epoch: i64,
    pub seq: u32,
}

impl Timetable {
    /// Departures from `code` timetabled within `[from, to]`. None if the code is unknown.
    pub fn scheduled(&self, code: &str, from: i64, to: i64) -> Option<Vec<Scheduled<'_>>> {
        let stops = self.codes.get(code)?;
        let mut out = Vec::new();
        let back = self.max_dep as u64 / 86_400 + 1;
        let mut date = days_before(local_date(from), back);
        let last = local_date(to);
        while date <= last {
            let base = service_day_base(date);
            let (lo, hi) = (from - base, to - base);
            if hi >= 0 {
                let lo = lo.max(0) as u32;
                let hi = hi.min(u32::MAX as i64) as u32;
                let mut runs: Vec<Option<bool>> = vec![None; self.services.len()];
                for &s in stops {
                    let s = s as usize;
                    let ts = &self.times[self.offsets[s] as usize..self.offsets[s + 1] as usize];
                    let start = ts.partition_point(|t| t.dep < lo);
                    for t in ts[start..].iter().take_while(|t| t.dep <= hi) {
                        let trip = &self.trips[t.trip as usize];
                        let svc = trip.service as usize;
                        if !*runs[svc].get_or_insert_with(|| self.runs(trip.service, date)) {
                            continue;
                        }
                        out.push(Scheduled {
                            trip_id: &trip.id,
                            route: &self.strings[trip.route as usize],
                            headsign: &self.strings[t.headsign as usize],
                            date,
                            epoch: base + t.dep as i64,
                            seq: t.seq,
                        });
                    }
                }
            }
            date = date.succ_opt().unwrap();
        }
        Some(out)
    }

    fn runs(&self, service: u32, date: NaiveDate) -> bool {
        if let Some(&on) = self.exceptions.get(&(service, date)) {
            return on;
        }
        let s = &self.services[service as usize];
        match s.range {
            Some((a, b)) => a <= date && date <= b && s.days & (1 << date.weekday().num_days_from_monday()) != 0,
            None => false,
        }
    }

    pub fn trip_count(&self) -> usize {
        self.trips.len()
    }
    pub fn stop_time_count(&self) -> usize {
        self.times.len()
    }
}

// ---------------------------------------------------------------- loading

#[derive(Default)]
struct Interner {
    map: HashMap<Box<str>, u32>,
    list: Vec<Box<str>>,
}

impl Interner {
    fn get(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.list.len() as u32;
        self.list.push(s.into());
        self.map.insert(s.into(), i);
        i
    }
}

struct Cols(HashMap<String, usize>);

impl Cols {
    fn idx(&self, name: &str) -> Option<usize> {
        self.0.get(name).copied()
    }
    fn need(&self, file: &str, name: &str) -> Result<usize> {
        self.idx(name).with_context(|| format!("{file}: no {name} column"))
    }
}

fn field(rec: &csv::ByteRecord, i: Option<usize>) -> &str {
    i.and_then(|i| rec.get(i)).and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("").trim()
}

/// Calls `f` for each row of `name`. Returns false if the file isn't in the zip.
fn each_row<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    mut f: impl FnMut(&Cols, &csv::ByteRecord) -> Result<()>,
) -> Result<bool> {
    let file = match zip.by_name(name) {
        Ok(f) => f,
        Err(zip::result::ZipError::FileNotFound) => return Ok(false),
        Err(e) => return Err(e).context(name.to_string()),
    };
    let mut rdr = csv::ReaderBuilder::new().flexible(true).from_reader(file);
    let cols = Cols(
        rdr.byte_headers()?
            .iter()
            .enumerate()
            .map(|(i, h)| (String::from_utf8_lossy(h).trim().trim_start_matches('\u{feff}').to_string(), i))
            .collect(),
    );
    let mut rec = csv::ByteRecord::new();
    while rdr.read_byte_record(&mut rec).with_context(|| name.to_string())? {
        f(&cols, &rec)?;
    }
    Ok(true)
}

struct RawStop {
    code: String,
    name: String,
    lat: f64,
    lon: f64,
    location_type: u8,
    parent: String,
    // AT versions stops by date within one feed; the newest wins for the stop list.
    valid: (NaiveDate, NaiveDate),
}

pub fn load<R: Read + Seek>(reader: R) -> Result<Timetable> {
    let mut zip = zip::ZipArchive::new(reader).context("not a zip")?;
    let mut strings = Interner::default();

    let mut version = String::new();
    each_row(&mut zip, "feed_info.txt", |c, r| {
        version = field(r, c.idx("feed_version")).to_string();
        Ok(())
    })?;

    // Services
    let mut service_ids: HashMap<String, u32> = HashMap::new();
    let mut services: Vec<Service> = Vec::new();
    let mut service = |id: &str, services: &mut Vec<Service>| -> u32 {
        *service_ids.entry(id.to_string()).or_insert_with(|| {
            services.push(Service::default());
            services.len() as u32 - 1
        })
    };
    each_row(&mut zip, "calendar.txt", |c, r| {
        let s = service(field(r, Some(c.need("calendar.txt", "service_id")?)), &mut services);
        let mut days = 0u8;
        for (bit, day) in ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"].iter().enumerate() {
            if field(r, c.idx(day)) == "1" {
                days |= 1 << bit;
            }
        }
        let range = parse_ymd(field(r, c.idx("start_date"))).zip(parse_ymd(field(r, c.idx("end_date"))));
        services[s as usize] = Service { days, range };
        Ok(())
    })?;
    let mut exceptions = HashMap::new();
    each_row(&mut zip, "calendar_dates.txt", |c, r| {
        let s = service(field(r, Some(c.need("calendar_dates.txt", "service_id")?)), &mut services);
        if let Some(date) = parse_ymd(field(r, c.idx("date"))) {
            match field(r, c.idx("exception_type")) {
                "1" => exceptions.insert((s, date), true),
                "2" => exceptions.insert((s, date), false),
                _ => None,
            };
        }
        Ok(())
    })?;

    // Routes
    let mut routes: HashMap<String, u32> = HashMap::new();
    if !each_row(&mut zip, "routes.txt", |c, r| {
        let short = field(r, c.idx("route_short_name"));
        let name = if short.is_empty() { field(r, c.idx("route_long_name")) } else { short };
        routes.insert(field(r, Some(c.need("routes.txt", "route_id")?)).to_string(), strings.get(name));
        Ok(())
    })? {
        bail!("no routes.txt");
    }

    // Stops
    let mut stop_ids: HashMap<String, u32> = HashMap::new();
    let mut raw: Vec<RawStop> = Vec::new();
    if !each_row(&mut zip, "stops.txt", |c, r| {
        let id = field(r, Some(c.need("stops.txt", "stop_id")?));
        let code = field(r, c.idx("stop_code"));
        let num = |s: &str| s.parse::<f64>().unwrap_or(0.0);
        stop_ids.insert(id.to_string(), raw.len() as u32);
        raw.push(RawStop {
            code: if code.is_empty() { id } else { code }.to_string(),
            name: field(r, c.idx("stop_name")).to_string(),
            lat: num(field(r, c.idx("stop_lat"))),
            lon: num(field(r, c.idx("stop_lon"))),
            location_type: field(r, c.idx("location_type")).parse().unwrap_or(0),
            parent: field(r, c.idx("parent_station")).to_string(),
            valid: (
                parse_ymd(field(r, c.idx("start_date"))).unwrap_or(NaiveDate::MIN),
                parse_ymd(field(r, c.idx("end_date"))).unwrap_or(NaiveDate::MAX),
            ),
        });
        Ok(())
    })? {
        bail!("no stops.txt");
    }

    // Trips
    let mut trip_ids: HashMap<Box<str>, (u32, u32)> = HashMap::new(); // -> (trip index, trip headsign)
    let mut trips: Vec<Trip> = Vec::new();
    if !each_row(&mut zip, "trips.txt", |c, r| {
        let id = field(r, Some(c.need("trips.txt", "trip_id")?));
        let Some(&route) = routes.get(field(r, c.idx("route_id"))) else { return Ok(()) };
        let svc = service(field(r, c.idx("service_id")), &mut services);
        let headsign = strings.get(field(r, c.idx("trip_headsign")));
        trip_ids.insert(id.into(), (trips.len() as u32, headsign));
        trips.push(Trip { id: id.into(), route, service: svc });
        Ok(())
    })? {
        bail!("no trips.txt");
    }

    // Stop times
    let mut rows: Vec<(u32, StopTime)> = Vec::new();
    let mut max_dep = 0;
    if !each_row(&mut zip, "stop_times.txt", |c, r| {
        let f = "stop_times.txt";
        let (ti, si, di, ai, qi) = (
            Some(c.need(f, "trip_id")?),
            Some(c.need(f, "stop_id")?),
            c.idx("departure_time"),
            c.idx("arrival_time"),
            c.idx("stop_sequence"),
        );
        if field(r, c.idx("pickup_type")) == "1" {
            return Ok(()); // no boarding here, e.g. the end of the line: not a departure
        }
        let (Some(&(trip, trip_headsign)), Some(&stop)) = (trip_ids.get(field(r, ti)), stop_ids.get(field(r, si))) else {
            return Ok(());
        };
        let dep = match parse_gtfs_time(field(r, di).as_bytes()) {
            Some(t) => t,
            None => match parse_gtfs_time(field(r, ai).as_bytes()) {
                Some(t) => t,
                None => return Ok(()), // untimed stop
            },
        };
        let hs = field(r, c.idx("stop_headsign"));
        let headsign = if hs.is_empty() { trip_headsign } else { strings.get(hs) };
        max_dep = max_dep.max(dep);
        rows.push((stop, StopTime { dep, trip, headsign, seq: field(r, qi).parse().unwrap_or(0) }));
        Ok(())
    })? {
        bail!("no stop_times.txt");
    }
    drop(trip_ids);
    if rows.is_empty() {
        bail!("no usable stop times");
    }
    rows.sort_unstable_by_key(|(s, t)| (*s, t.dep));
    let mut offsets = vec![0u32; raw.len() + 1];
    for (s, _) in &rows {
        offsets[*s as usize + 1] += 1;
    }
    for i in 1..offsets.len() {
        offsets[i] += offsets[i - 1];
    }
    let times: Vec<StopTime> = rows.into_iter().map(|(_, t)| t).collect();

    // Codes, and the public stop list (one entry per code)
    let mut codes: HashMap<Box<str>, Vec<u32>> = HashMap::new();
    let mut listed: HashMap<&str, &RawStop> = HashMap::new();
    for (i, s) in raw.iter().enumerate() {
        if s.location_type > 1 {
            continue; // entrances, nodes, boarding areas
        }
        codes.entry(s.code.as_str().into()).or_default().push(i as u32);
        if let Some(p) = stop_ids.get(&s.parent).map(|&p| &raw[p as usize]) {
            codes.entry(p.code.as_str().into()).or_default().push(i as u32);
        }
        let better = match listed.get(s.code.as_str()) {
            Some(old) => (s.valid.1, s.valid.0) > (old.valid.1, old.valid.0),
            None => true,
        };
        if better {
            listed.insert(&s.code, s);
        }
    }
    for v in codes.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    let mut list: Vec<ListedStop> = listed
        .into_values()
        .map(|s| ListedStop { code: s.code.as_str().into(), name: s.name.as_str().into(), lat: s.lat, lon: s.lon })
        .collect();
    list.sort_by(|a, b| (a.code.len(), &a.code).cmp(&(b.code.len(), &b.code)));
    let stop_count = list.len();
    let stops_json = serde_json::to_vec(&serde_json::json!({ "stops": list }))?;
    let stops_etag = format!("\"{:016x}\"", fnv1a(&stops_json));

    Ok(Timetable {
        version,
        codes,
        offsets,
        times,
        trips,
        strings: strings.list,
        services,
        exceptions,
        max_dep,
        stop_count,
        stops_json: Bytes::from(stops_json),
        stops_etag,
    })
}

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::time::gtfs_time_to_epoch;
    use std::io::{Cursor, Write};

    /// A small feed: route 25B through stop 1001 and a two-platform station 500 (code "500").
    pub fn sample_zip() -> Vec<u8> {
        let files: &[(&str, &str)] = &[
            ("feed_info.txt", "feed_publisher_name,feed_version\nAT,v1\n"),
            ("calendar.txt", "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
                WK,1,1,1,1,1,0,0,20261201,20270331\n"),
            // no service on Christmas Day, extra service on a Sunday
            ("calendar_dates.txt", "service_id,date,exception_type\nWK,20261225,2\nWK,20261227,1\n"),
            ("routes.txt", "\u{feff}route_id,agency_id,route_short_name,route_long_name,route_type\nR1,AT,25B,Long,3\nR2,AT,,Western Line,2\n"),
            ("stops.txt", "stop_id,stop_code,stop_name,stop_lat,stop_lon,location_type,parent_station,start_date,end_date\n\
                1001-old,1001,Old Name,-36.80,174.70,0,,20261201,20261219\n\
                1001-new,1001,Ōtāhuhu Rd,-36.81,174.71,0,,20261220,20270331\n\
                500-st,500,Central Station,-36.85,174.76,1,,,\n\
                501-a,501,Platform 1,-36.85,174.76,0,500-st,,\n\
                502-b,502,Platform 2,-36.85,174.76,0,500-st,,\n\
                9-end,9,Terminus,-36.9,174.8,0,,,\n"),
            ("trips.txt", "route_id,service_id,trip_id,trip_headsign\nR1,WK,T1,City\nR1,WK,T2,City\nR2,WK,T3,Swanson\n"),
            ("stop_times.txt", "trip_id,arrival_time,departure_time,stop_id,stop_sequence,stop_headsign,pickup_type\n\
                T1,08:00:00,08:00:00,1001-new,1,CITY,0\n\
                T1,08:10:00,08:10:00,501-a,2,CITY,0\n\
                T1,08:20:00,08:20:00,9-end,3,,1\n\
                T2,24:10:00,24:10:00,1001-new,1,,0\n\
                T3,09:00:00,09:00:00,502-b,1,,0\n"),
        ];
        let mut buf = Cursor::new(Vec::new());
        let mut w = zip::ZipWriter::new(&mut buf);
        for (name, body) in files {
            w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(body.replace("                ", "").as_bytes()).unwrap();
        }
        w.finish().unwrap();
        buf.into_inner()
    }

    pub fn sample() -> Timetable {
        load(Cursor::new(sample_zip())).unwrap()
    }

    fn d(m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(if m == 12 { 2026 } else { 2027 }, m, day).unwrap()
    }
    fn at(m: u32, day: u32, hms: &str) -> i64 {
        gtfs_time_to_epoch(d(m, day), hms).unwrap()
    }

    #[test]
    fn loads_and_lists_stops() {
        let tt = sample();
        assert_eq!(tt.version, "v1");
        assert_eq!(tt.trip_count(), 3);
        assert_eq!(tt.stop_time_count(), 4, "pickup_type=1 row skipped");
        let v: serde_json::Value = serde_json::from_slice(&tt.stops_json).unwrap();
        let stops = v["stops"].as_array().unwrap();
        let codes: Vec<&str> = stops.iter().map(|s| s["code"].as_str().unwrap()).collect();
        assert_eq!(codes, ["9", "500", "501", "502", "1001"]);
        assert_eq!(stops[4]["name"], "Ōtāhuhu Rd", "newest version of a stop wins");
        assert!(tt.stops_etag.starts_with('"'));
    }

    #[test]
    fn scheduled_by_code() {
        let tt = sample();
        // Thu 24 Dec
        let day = tt.scheduled("1001", at(12, 24, "07:00:00"), at(12, 24, "10:00:00")).unwrap();
        assert_eq!(day.len(), 1);
        assert_eq!((day[0].trip_id, day[0].route, day[0].headsign, day[0].seq), ("T1", "25B", "CITY", 1));
        assert!(tt.scheduled("nope", 0, 1).is_none());
        assert!(tt.scheduled("9", at(12, 24, "07:00:00"), at(12, 24, "10:00:00")).unwrap().is_empty());
        // Station code covers both platforms; route with no short name uses the long name
        let st = tt.scheduled("500", at(12, 24, "07:00:00"), at(12, 24, "10:00:00")).unwrap();
        let mut got: Vec<_> = st.iter().map(|s| (s.route, s.headsign)).collect();
        got.sort();
        assert_eq!(got, [("25B", "CITY"), ("Western Line", "Swanson")]);
    }

    #[test]
    fn calendar_exceptions_and_after_midnight() {
        let tt = sample();
        // 24:10 on Thu 24th is 00:10 on Fri 25th, found from the previous service day; headsign falls back to the trip's
        let late = tt.scheduled("1001", at(12, 25, "00:00:00"), at(12, 25, "01:00:00")).unwrap();
        assert_eq!(late.len(), 1);
        assert_eq!((late[0].trip_id, late[0].headsign, late[0].date), ("T2", "City", d(12, 24)));
        // Christmas removed, Sunday 27th added, Saturday 26th not running
        let count = |m, day| tt.scheduled("1001", at(m, day, "07:00:00"), at(m, day, "09:00:00")).unwrap().len();
        assert_eq!((count(12, 25), count(12, 26), count(12, 27), count(12, 28)), (0, 0, 1, 1));
    }
}
