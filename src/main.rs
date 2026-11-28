mod cache;
mod snapshot;

use axum::{Json, Router, extract::State, routing::get};
use cache::SnapshotCache;
use serde::Serialize;
use std::{
    io::IsTerminal,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tower_http::{compression::CompressionLayer, cors::CorsLayer};
use tracing_subscriber::filter::LevelFilter;

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_CACHE_TTL_SECONDS: u64 = 60 * 5;
const RETRY_BACKOFF: Duration = Duration::from_secs(30);
const COLD_START_WAIT: Duration = Duration::from_mins(1);

#[derive(Clone, Debug, Serialize)]
struct SnapshotContainer {
    update_interval: u64,
    snapshot: Arc<snapshot::Snapshot>,
}

struct AppState {
    cache: Arc<SnapshotCache>,
}

async fn index() -> &'static str {
    "Hello, CRAN!"
}

async fn snap(State(state): State<Arc<AppState>>) -> Json<SnapshotContainer> {
    let started = Instant::now();
    let lookup = state.cache.get().await;
    // Usage log: deliberately nothing about the client.
    tracing::info!(
        served = %lookup.served,
        duration_ms = started.elapsed().as_millis(),
        age_s = lookup.age.map(|age| age.as_secs()),
        submissions = lookup.snapshot.submission_count(),
        "GET /snap"
    );
    Json(SnapshotContainer {
        update_interval: state.cache.ttl().as_secs(),
        snapshot: lookup.snapshot,
    })
}

/// Reads `name` from the environment, falling back to `default` if unset or invalid.
fn env_or<T: FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) => value.parse().unwrap_or_else(|_| {
            tracing::warn!("Ignoring invalid {name}={value:?}");
            default
        }),
        Err(_) => default,
    }
}

/// Completes on Ctrl-C (SIGINT on Unix), or on SIGTERM on Unix.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("Shutting down");
}

#[tokio::main]
async fn main() {
    // RUST_LOG takes a single level (e.g. `debug`); the default is INFO.
    let log_level = std::env::var("RUST_LOG").ok();
    let max_level = log_level.as_deref().and_then(|level| level.parse().ok());
    tracing_subscriber::fmt()
        .with_max_level(max_level.unwrap_or(LevelFilter::INFO))
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    if let (Some(level), None) = (&log_level, max_level) {
        tracing::warn!("Ignoring invalid RUST_LOG={level:?}");
    }

    let port: u16 = env_or("PORT", DEFAULT_PORT);
    let ttl = Duration::from_secs(env_or("CACHE_TTL_SECONDS", DEFAULT_CACHE_TTL_SECONDS));

    let cache = SnapshotCache::new(cache::Config {
        ttl,
        retry_backoff: RETRY_BACKOFF,
        cold_start_wait: COLD_START_WAIT,
    });
    let state = Arc::new(AppState {
        cache: Arc::clone(&cache),
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/snap", get(snap))
        .layer(CompressionLayer::new())
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = ("0.0.0.0", port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|err| panic!("Failed to bind to port {port}: {err}"));

    tracing::info!("Listening on 0.0.0.0:{port} (cache TTL {ttl:?})");

    axum::serve(listener, app)
        .with_graceful_shutdown({
            let cache = Arc::clone(&cache);
            async move {
                shutdown_signal().await;
                // Unblock requests waiting for a first capture, and let the runtime exit
                // without waiting for the blocking FTP task.
                cache.abort_refresh();
            }
        })
        .await
        .expect("Server error");

    cache.abort_refresh();
    cache.log_counters();
}
