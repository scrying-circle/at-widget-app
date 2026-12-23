mod api;
mod config;
mod departures;
mod feeds;
mod gtfs;
mod limit;
mod realtime;
mod time;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use tracing::info;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let cfg = config::Config::from_env()?;
    std::fs::create_dir_all(&cfg.data_dir).with_context(|| format!("creating {}", cfg.data_dir.display()))?;
    let addr = SocketAddr::from(([0, 0, 0, 0], cfg.port));
    match &cfg.client_ip_header {
        Some(h) => info!("rate limiting by the {h} header"),
        None => info!("rate limiting by socket address (set CLIENT_IP_HEADER behind a proxy)"),
    }
    let state = Arc::new(api::AppState::new(cfg));

    let http = feeds::client();
    tokio::spawn(feeds::static_loop(state.clone(), http.clone()));
    tokio::spawn(feeds::realtime_loop(state.clone(), http));

    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
    info!("listening on {addr}");
    axum::serve(listener, api::router(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
            info!("shutting down");
        })
        .await?;
    Ok(())
}
