//! HTTP API: the contract in the app's BACKEND.md.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tower_http::compression::CompressionLayer;

use crate::config::Config;
use crate::departures::{Rules, merge};
use crate::gtfs::Timetable;
use crate::limit::Limiter;
use crate::realtime::Realtime;

pub struct AppState {
    pub cfg: Config,
    pub rules: Rules,
    pub limiter: Limiter,
    pub now: fn() -> i64,
    timetable: RwLock<Option<Arc<Timetable>>>,
    realtime: RwLock<Option<Arc<Realtime>>>,
}

impl AppState {
    pub fn new(cfg: Config) -> Self {
        AppState {
            limiter: Limiter::new(cfg.rate_limit_per_min),
            cfg,
            rules: Rules::default(),
            now: crate::time::now,
            timetable: RwLock::new(None),
            realtime: RwLock::new(None),
        }
    }
    pub fn timetable(&self) -> Option<Arc<Timetable>> {
        self.timetable.read().unwrap().clone()
    }
    pub fn set_timetable(&self, t: Timetable) {
        *self.timetable.write().unwrap() = Some(Arc::new(t));
    }
    pub fn realtime(&self) -> Option<Arc<Realtime>> {
        self.realtime.read().unwrap().clone()
    }
    pub fn set_realtime(&self, r: Realtime) {
        *self.realtime.write().unwrap() = Some(Arc::new(r));
    }
}

type St = State<Arc<AppState>>;

pub fn router(state: Arc<AppState>) -> Router {
    let v1 = Router::new()
        .route("/v1/stops", get(stops))
        .route("/v1/stops/{code}/departures", get(departures))
        .route_layer(middleware::from_fn_with_state(state.clone(), rate_limit));
    Router::new()
        .merge(v1)
        .route("/healthz", get(health))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "not found", None) })
        .layer(CompressionLayer::new())
        .with_state(state)
}

fn error(status: StatusCode, msg: &str, retry_after: Option<u64>) -> Response {
    let mut r = (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({ "error": msg }))).into_response();
    if let Some(s) = retry_after {
        r.headers_mut().insert(header::RETRY_AFTER, s.into());
    }
    r
}

fn loading() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "timetable is loading", Some(30))
}

fn client_ip(cfg: &Config, req: &Request) -> Option<IpAddr> {
    if let Some(h) = &cfg.client_ip_header {
        // The proxy appends the address it saw, so the last entry is the one to trust.
        let from_header = req.headers().get(h.as_str()).and_then(|v| v.to_str().ok());
        if let Some(ip) = from_header.and_then(|v| v.rsplit(',').next()).and_then(|v| v.trim().parse().ok()) {
            return Some(ip);
        }
    }
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip())
}

async fn rate_limit(State(s): St, req: Request, next: Next) -> Response {
    if let Some(ip) = client_ip(&s.cfg, &req)
        && let Err(wait) = s.limiter.check(ip)
    {
        return error(StatusCode::TOO_MANY_REQUESTS, "too many requests", Some(wait));
    }
    next.run(req).await
}

async fn departures(State(s): St, Path(code): Path<String>) -> Response {
    let Some(tt) = s.timetable() else { return loading() };
    let code = code.trim();
    let now = (s.now)();
    let (from, to) = s.rules.window(now);
    let Some(scheduled) = tt.scheduled(code, from, to) else {
        return error(StatusCode::NOT_FOUND, "unknown stop", None);
    };
    let rt = s.realtime();
    let list = merge(scheduled, rt.as_deref(), now, &s.rules);
    (
        [(header::CACHE_CONTROL, "public, max-age=15, s-maxage=15")],
        Json(json!({ "stop": code, "generated_at": now, "departures": list })),
    )
        .into_response()
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers.get_all(header::IF_NONE_MATCH).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|t| {
        let t = t.trim();
        t == "*" || t.trim_start_matches("W/") == etag
    })
}

async fn stops(State(s): St, headers: HeaderMap) -> Response {
    let Some(tt) = s.timetable() else { return loading() };
    let etag = HeaderValue::from_str(&tt.stops_etag).unwrap();
    let cache = (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
    if etag_matches(&headers, &tt.stops_etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag), cache]).into_response();
    }
    let json = (header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"));
    ([(header::ETAG, etag), cache, json], tt.stops_json.clone()).into_response()
}

async fn health(State(s): St) -> Response {
    let now = (s.now)();
    let rt = s.realtime();
    let body = |tt: Option<&Timetable>| {
        Json(json!({
            "timetable": tt.map(|t| json!({ "version": t.version, "stops": t.stop_count, "trips": t.trip_count(), "stop_times": t.stop_time_count() })),
            "realtime": rt.as_ref().map(|r| json!({ "trips": r.len(), "feed_age_secs": now - r.header_ts, "fetched_secs_ago": now - r.fetched_at })),
        }))
    };
    match s.timetable() {
        Some(tt) => (StatusCode::OK, body(Some(&tt))).into_response(),
        None => (StatusCode::SERVICE_UNAVAILABLE, body(None)).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtfs::tests::sample;
    use crate::realtime::tests::rt;
    use crate::realtime::{RtTrip, StopUpdate};
    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    // Thu 24 Dec 2026, 07:55 NZDT. T1 leaves stop 1001 at 08:00.
    fn now() -> i64 {
        crate::time::gtfs_time_to_epoch(chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(), "07:55:00").unwrap()
    }

    fn state(per_min: u32) -> Arc<AppState> {
        let cfg = Config {
            at_api_key: "x".into(),
            port: 0,
            data_dir: "/nonexistent".into(),
            gtfs_url: String::new(),
            realtime_url: String::new(),
            realtime_every: std::time::Duration::from_secs(30),
            static_every: std::time::Duration::from_secs(3600),
            rate_limit_per_min: per_min,
            client_ip_header: Some("x-forwarded-for".into()),
        };
        let mut s = AppState::new(cfg);
        s.now = now;
        Arc::new(s)
    }

    async fn get(app: &Router, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut req = Request::get(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (parts.status, parts.headers, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn loading_then_departures() {
        let s = state(100);
        let app = router(s.clone());
        let (code, h, _) = get(&app, "/v1/stops/1001/departures", &[]).await;
        assert_eq!((code, h.get("retry-after").unwrap().to_str().unwrap()), (StatusCode::SERVICE_UNAVAILABLE, "30"));
        assert_eq!(get(&app, "/healthz", &[]).await.0, StatusCode::SERVICE_UNAVAILABLE);

        s.set_timetable(sample());
        let t1 = RtTrip {
            start_date: None,
            cancelled: false,
            updated: Some(now() - 5),
            delay: None,
            stops: vec![StopUpdate { seq: 1, time: Some(now() + 400), delay: Some(100), skipped: false }],
        };
        s.set_realtime(rt(now() - 5, vec![("T1", t1)]));

        let (code, h, v) = get(&app, "/v1/stops/1001/departures", &[]).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(h["cache-control"], "public, max-age=15, s-maxage=15");
        assert_eq!(v["stop"], "1001");
        assert_eq!(v["generated_at"], now());
        assert_eq!(
            v["departures"],
            json!([{ "trip_id": "T1", "route": "25B", "headsign": "CITY", "scheduled": now() + 300, "expected": now() + 400, "cancelled": false }])
        );
        // Known stop, nothing coming: 200 with an empty list. Unknown: 404.
        let (code, _, v) = get(&app, "/v1/stops/9/departures", &[]).await;
        assert_eq!((code, v["departures"].as_array().unwrap().len()), (StatusCode::OK, 0));
        assert_eq!(get(&app, "/v1/stops/424242/departures", &[]).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/v2/whatever", &[]).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&app, "/healthz", &[]).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn stops_etag_and_gzip() {
        let s = state(100);
        s.set_timetable(sample());
        let app = router(s);
        let (code, h, v) = get(&app, "/v1/stops", &[]).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["stops"][4], json!({ "code": "1001", "name": "Ōtāhuhu Rd", "lat": -36.81, "lon": 174.71 }));
        let etag = h["etag"].to_str().unwrap().to_string();
        let (code, h2, _) = get(&app, "/v1/stops", &[("if-none-match", &etag)]).await;
        assert_eq!((code, h2["etag"].to_str().unwrap()), (StatusCode::NOT_MODIFIED, etag.as_str()));
        let weak = format!("W/{etag}");
        assert_eq!(get(&app, "/v1/stops", &[("if-none-match", &weak)]).await.0, StatusCode::NOT_MODIFIED);
        assert_eq!(get(&app, "/v1/stops", &[("if-none-match", "\"other\"")]).await.0, StatusCode::OK);

        let res = app.oneshot(Request::get("/v1/stops").header("accept-encoding", "gzip").body(Body::empty()).unwrap());
        assert_eq!(res.await.unwrap().headers()["content-encoding"], "gzip");
    }

    #[tokio::test]
    async fn rate_limited_per_client() {
        let s = state(2);
        s.set_timetable(sample());
        let app = router(s);
        let a = [("x-forwarded-for", "9.9.9.9, 1.1.1.1")];
        assert_eq!(get(&app, "/v1/stops/1001/departures", &a).await.0, StatusCode::OK);
        assert_eq!(get(&app, "/v1/stops/1001/departures", &a).await.0, StatusCode::OK);
        let (code, h, _) = get(&app, "/v1/stops/1001/departures", &a).await;
        assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(h["retry-after"], "30");
        // the trusted (last) entry identifies the client, not a spoofable first one
        assert_eq!(get(&app, "/v1/stops/1001/departures", &[("x-forwarded-for", "9.9.9.9, 2.2.2.2")]).await.0, StatusCode::OK);
        assert_eq!(get(&app, "/healthz", &a).await.0, StatusCode::OK, "health isn't limited");
    }
}
