# AT Board server

Caching server for the AT Board widget. Implements `BACKEND.md` (v1) from the app repo.

It keeps the AT timetable in memory, polls AT's whole-network realtime feed every 30 s (20,160 calls a
week against the 35,000 limit, however many users there are), and answers from memory.
Measured locally: ~40 MB RAM, timetable parsed in ~0.6 s, ~35k requests/s.

## Run locally

```sh
echo 'AT_API_KEY=...' > .env          # Realtime Compat API key from dev-portal.at.govt.nz
set -a; . ./.env; set +a
cargo run --release                   # http://localhost:8080
cargo test
```

Try `/v1/stops/100/departures` (Papatoetoe station), `/v1/stops`, `/healthz`.

## Configuration (environment)

| Variable | Default | |
|---|---|---|
| `AT_API_KEY` | required | Only used for realtime. The timetable zip is public. |
| `PORT` | `8080` | |
| `CLIENT_IP_HEADER` | unset | Header with the real client IP behind a proxy. **Set `x-real-ip` on Railway.** For `x-forwarded-for` the last entry is used. Unset = socket address. |
| `RATE_LIMIT_PER_MIN` | `120` | Per client IP (IPv6 per /64). Generous because carriers share IPv4 addresses. |
| `REALTIME_POLL_SECS` | `30` | Minimum 10. Keep at 30 or above for the weekly quota. |
| `GTFS_CHECK_HOURS` | `3` | Conditional GET of the timetable zip. A 304 costs nothing, and checking often means a new feed (new trip ids) is picked up soon after AT publishes it. |
| `DATA_DIR` | `data` (`/tmp/at-board` in Docker) | Caches the zip so restarts skip the download. Optional. |
| `GTFS_URL`, `REALTIME_URL` | AT's | |
| `RUST_LOG` | `info` | |

## Deploy to Railway

1. Push this directory to its own GitHub repo, and create a Railway service from it. It builds the
   `Dockerfile`, and `railway.json` sets the health check to `/healthz`.
2. Set variables: `AT_API_KEY`, `CLIENT_IP_HEADER=x-real-ip`.
3. Generate a domain. Put `atboard.serverUrl=https://<domain>` in the app's `gradle.properties`.

Keep one replica: each replica polls AT on its own.
No volume is needed. Each restart re-downloads the 29 MB zip from AT's public site.

To check the IP header after deploying, look for `rate limiting by the x-real-ip header` in the logs. Then,
from two different networks (phone on mobile data, and wifi), run `RATE_LIMIT_PER_MIN=2`. One should
get 429s without the other being affected. If everyone shares one bucket, the header is wrong.

## How departures are worked out

- `{code}` is the stop code. A station's code (e.g. `100`) covers all its platforms. AT keeps old and new
  versions of a stop in one feed with different `stop_id`s, and both versions count.
- Timetable window: scheduled from 30 min ago to 3 h ahead, across service days (`24:10:00` is the day
  before; times count from noon minus 12 h). Max 60, sorted by expected time, then scheduled time.
- Headsign is `stop_headsign`, the short text the physical signs show (e.g. `BRITOMART`). If that's
  missing, it uses `trip_headsign`. Stops where you can't board (end of the line) are not listed.
- Realtime is matched by trip id and service date. AT gives one `stop_time_update` per trip, for
  where the vehicle is now:
  - update for a later stop: the bus has gone, so the departure is dropped;
  - update for this stop: its time is used;
  - update for an earlier stop: its delay is added to this stop's scheduled time (trip-level delay
    if the stop has none);
  - trip cancelled or this stop skipped: `cancelled: true`.
- `expected` is only sent when the feed header is under 2 min old **and** that trip's own update is
  under 10 min old. AT's feed carries leftovers: finished trips, and vehicles assigned hours before
  departure with delay 0. Without the second check those would show as live.
- Departures more than 60 s in the past (expected, or scheduled if not live) are dropped. So a bus
  timetabled 20 min ago stays only if realtime says it's still coming.

## Layout

```
src/time.rs        service days, GTFS times, Auckland time zone
src/gtfs.rs        timetable zip -> compact indexes (16 bytes per stop time); stop list + ETag
src/realtime.rs    AT trip-update JSON (object-or-array stop_time_update, numbers as strings)
src/departures.rs  the merge rules above
src/api.rs         routes, caching headers, 304s, rate-limit middleware
src/feeds.rs       background polling; new timetable swapped in only after it parses
src/limit.rs       token bucket per client
```
