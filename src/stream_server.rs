//! Minimal HTTP server that serves the rolling HLS playlist + segments
//! ffmpeg writes to `hls_dir`, so the Android TV can pull
//! `http://<laptop-ip>:<port>/live.m3u8` like any other live stream.

use axum::http::{header, HeaderValue};
use axum::Router;
use std::path::PathBuf;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::info;

pub fn router(hls_dir: PathBuf) -> Router {
    // Live HLS playlists/segments must never be cached, or the TV will keep
    // replaying stale segments.
    let no_cache = SetResponseHeaderLayer::overriding(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    // The Cast receiver is a web page and only plays HLS that allows CORS.
    let cors = SetResponseHeaderLayer::overriding(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );

    Router::new()
        .fallback_service(ServeDir::new(hls_dir))
        .layer(no_cache)
        .layer(cors)
}

pub async fn serve(listener: TcpListener, hls_dir: PathBuf) -> anyhow::Result<()> {
    info!(addr = ?listener.local_addr(), "HTTP server listening");
    axum::serve(listener, router(hls_dir)).await?;
    Ok(())
}
