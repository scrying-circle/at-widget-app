use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub struct Config {
    pub at_api_key: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub gtfs_url: String,
    pub realtime_url: String,
    pub realtime_every: Duration,
    pub static_every: Duration,
    pub rate_limit_per_min: u32,
    /// Header holding the real client IP when behind a proxy (e.g. "x-real-ip" or
    /// "x-forwarded-for"; for the latter the last entry is used). Unset = socket address.
    pub client_ip_header: Option<String>,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn num<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match var(name) {
        Some(v) => v.parse().ok().with_context(|| format!("{name}: bad number {v:?}")),
        None => Ok(default),
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Config {
            at_api_key: var("AT_API_KEY").context("AT_API_KEY is not set")?,
            port: num("PORT", 8080)?,
            data_dir: var("DATA_DIR").unwrap_or_else(|| "data".into()).into(),
            gtfs_url: var("GTFS_URL").unwrap_or_else(|| "https://gtfs.at.govt.nz/gtfs.zip".into()),
            realtime_url: var("REALTIME_URL")
                .unwrap_or_else(|| "https://api.at.govt.nz/realtime/legacy/tripupdates".into()),
            realtime_every: Duration::from_secs(num("REALTIME_POLL_SECS", 30u64)?.max(10)),
            static_every: Duration::from_secs(num("GTFS_CHECK_HOURS", 3u64)?.max(1) * 3600),
            rate_limit_per_min: num("RATE_LIMIT_PER_MIN", 120)?,
            client_ip_header: var("CLIENT_IP_HEADER").map(|h| h.to_ascii_lowercase()),
        })
    }
}
