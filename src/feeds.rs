//! Background jobs: the static timetable (checked every few hours) and realtime (every 30 s).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, RETRY_AFTER};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::api::AppState;
use crate::{gtfs, realtime, time};

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("at-board-server/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("http client")
}

fn load_file(path: &Path) -> Result<gtfs::Timetable> {
    let started = Instant::now();
    let tt = gtfs::load(std::io::BufReader::new(std::fs::File::open(path)?))?;
    info!(
        version = tt.version,
        stops = tt.stop_count,
        trips = tt.trip_count(),
        stop_times = tt.stop_time_count(),
        ms = started.elapsed().as_millis() as u64,
        "timetable loaded"
    );
    Ok(tt)
}

async fn load_blocking(path: std::path::PathBuf) -> Result<gtfs::Timetable> {
    tokio::task::spawn_blocking(move || load_file(&path)).await?
}

/// Conditional GET of the GTFS zip. The new timetable replaces the old only once it has parsed.
async fn refresh_static(state: &AppState, http: &reqwest::Client) -> Result<()> {
    let dir = &state.cfg.data_dir;
    let (zip, part, meta) = (dir.join("gtfs.zip"), dir.join("gtfs.zip.part"), dir.join("gtfs.meta"));
    let mut req = http.get(&state.cfg.gtfs_url).timeout(Duration::from_secs(300));
    if state.timetable().is_some()
        && let Ok(m) = tokio::fs::read_to_string(&meta).await
    {
        let mut lines = m.lines();
        if let Some(etag) = lines.next().filter(|l| !l.is_empty()) {
            req = req.header(IF_NONE_MATCH, etag);
        }
        if let Some(lm) = lines.next().filter(|l| !l.is_empty()) {
            req = req.header(IF_MODIFIED_SINCE, lm);
        }
    }
    let mut res = req.send().await.context("GTFS download")?;
    if res.status() == StatusCode::NOT_MODIFIED {
        info!("timetable unchanged");
        return Ok(());
    }
    if !res.status().is_success() {
        bail!("GTFS download: HTTP {}", res.status());
    }
    let header = |name| res.headers().get(name).and_then(|v: &reqwest::header::HeaderValue| v.to_str().ok()).unwrap_or("").to_string();
    let new_meta = format!("{}\n{}\n", header(ETAG), header(LAST_MODIFIED));
    let mut file = tokio::fs::File::create(&part).await.context("writing GTFS zip")?;
    while let Some(chunk) = res.chunk().await.context("GTFS download")? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    let tt = match load_blocking(part.clone()).await {
        Ok(tt) => tt,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e.context("new GTFS zip didn't parse; keeping the old timetable"));
        }
    };
    tokio::fs::rename(&part, &zip).await?;
    tokio::fs::write(&meta, new_meta).await?;
    state.set_timetable(tt);
    Ok(())
}

pub async fn static_loop(state: Arc<AppState>, http: reqwest::Client) {
    let zip = state.cfg.data_dir.join("gtfs.zip");
    if zip.exists() {
        match load_blocking(zip.clone()).await {
            Ok(tt) => state.set_timetable(tt),
            Err(e) => warn!("cached timetable unusable: {e:#}"),
        }
    }
    loop {
        let wait = match refresh_static(&state, &http).await {
            Ok(()) => state.cfg.static_every,
            Err(e) => {
                warn!("{e:#}");
                Duration::from_secs(if state.timetable().is_some() { 1800 } else { 60 })
            }
        };
        tokio::time::sleep(wait).await;
    }
}

enum RtError {
    RetryAfter(u64),
    Other(anyhow::Error),
}

async fn fetch_realtime(state: &AppState, http: &reqwest::Client) -> Result<realtime::Realtime, RtError> {
    let res = http
        .get(&state.cfg.realtime_url)
        .header("Ocp-Apim-Subscription-Key", &state.cfg.at_api_key)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| RtError::Other(e.into()))?;
    let status = res.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let secs = res.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(300u64);
        return Err(RtError::RetryAfter(secs.min(3600)));
    }
    if !status.is_success() {
        return Err(RtError::Other(anyhow::anyhow!("HTTP {status}")));
    }
    let body = res.bytes().await.map_err(|e| RtError::Other(e.into()))?;
    realtime::parse(&body, time::now()).map_err(RtError::Other)
}

pub async fn realtime_loop(state: Arc<AppState>, http: reqwest::Client) {
    let mut tick = tokio::time::interval(state.cfg.realtime_every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut failing = false;
    loop {
        tick.tick().await;
        match fetch_realtime(&state, &http).await {
            Ok(rt) => {
                if failing {
                    info!(trips = rt.len(), "realtime feed back");
                    failing = false;
                }
                state.set_realtime(rt);
            }
            Err(RtError::RetryAfter(secs)) => {
                warn!("realtime: AT says slow down; waiting {secs} s");
                failing = true;
                tokio::time::sleep(Duration::from_secs(secs)).await;
            }
            Err(RtError::Other(e)) => {
                warn!("realtime: {e:#}");
                failing = true;
            }
        }
    }
}
