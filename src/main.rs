mod cache;
mod client;
mod cran;
mod ftp;
mod pretest;
mod snapshot;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use cache::{Served, SnapshotCache};
use cran::EnrichmentCache;
use pretest::{Outcome, Pretest, PretestResult};
use serde::Serialize;
use std::{
    io::IsTerminal,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tower_http::{compression::CompressionLayer, cors::CorsLayer};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    fmt,
    prelude::*,
};

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_CACHE_TTL_SECONDS: u64 = 60 * 5;
const RETRY_BACKOFF: Duration = Duration::from_secs(30);
/// Clients time out after 60 s, so a cold start must answer well before that.
const COLD_START_WAIT: Duration = Duration::from_secs(30);
/// `Retry-After` of the 503 sent while no capture has succeeded yet.
const NOT_READY_RETRY_AFTER_SECONDS: u64 = 15;
const DEFAULT_ENRICHMENT_TTL_SECONDS: u64 = 60 * 60;
const ENRICHMENT_RETRY_BACKOFF: Duration = Duration::from_mins(5);
/// How long a cold-start `/snap` waits for enrichment data after the first capture.
const ENRICHMENT_COLD_START_WAIT: Duration = Duration::from_secs(3);
const USER_AGENT: &str = concat!(
    "cransubs/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/nx10/cransubs-server)"
);

#[derive(Serialize)]
struct SnapshotContainer<'a> {
    update_interval: u64,
    snapshot: snapshot::EnrichedSnapshot<'a>,
}

struct AppState {
    cache: Arc<SnapshotCache>,
    enrichment: Arc<EnrichmentCache>,
    pretest: Arc<Pretest>,
}

async fn index() -> &'static str {
    "Hello, CRAN!"
}

/// The health check: never touches CRAN or the caches.
async fn health() -> &'static str {
    "ok"
}

/// The response while no capture has succeeded yet (cold start still running, or failed).
/// An empty snapshot would look like an empty queue to clients.
fn not_ready() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(
            header::RETRY_AFTER,
            NOT_READY_RETRY_AFTER_SECONDS.to_string(),
        )],
        Json(serde_json::json!({ "error": "snapshot not ready" })),
    )
        .into_response()
}

/// The coarse client class and user-agent bucket of a request, for the usage log; counted.
fn classify(state: &AppState, headers: &HeaderMap) -> (&'static str, &'static str) {
    let client = client::Client::of(headers);
    state.cache.record_client(client);
    (client.as_str(), client::Agent::of(headers).as_str())
}

async fn snap(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let started = Instant::now();
    let (client, agent) = classify(&state, &headers);
    // Runs concurrently with a cold start's first capture.
    state.enrichment.refresh_if_stale();
    let lookup = state.cache.get().await;
    if lookup.age.is_none() {
        tracing::warn!(
            served = %lookup.served,
            duration_ms = started.elapsed().as_millis(),
            client,
            agent,
            "GET /snap: no snapshot yet (503)"
        );
        return not_ready();
    }
    let enrichment = if lookup.served == Served::ColdStart {
        state.enrichment.wait(ENRICHMENT_COLD_START_WAIT).await
    } else {
        state.enrichment.current()
    };
    // Usage log: about the client, only the coarse `client` and `agent` classes.
    tracing::info!(
        served = %lookup.served,
        duration_ms = started.elapsed().as_millis(),
        age_s = lookup.age.map(|age| age.as_secs()),
        submissions = lookup.snapshot.submission_count(),
        enriched = enrichment.is_some(),
        client,
        agent,
        "GET /snap"
    );
    Json(SnapshotContainer {
        update_interval: state.cache.ttl().as_secs(),
        snapshot: lookup.snapshot.enriched(enrichment.as_deref()),
    })
    .into_response()
}

async fn pretest(
    State(state): State<Arc<AppState>>,
    Path((pkg_name, pkg_version)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let (client, agent) = classify(&state, &headers);
    let lookup = state.cache.get_uncounted().await;
    if lookup.age.is_none() {
        tracing::warn!(outcome = "no_snapshot", client, agent, "GET /pretest");
        return not_ready();
    }
    let Some(submission) = lookup.snapshot.find(&pkg_name, &pkg_version) else {
        // The names come from the client, so they are not logged.
        tracing::info!(outcome = "not_in_snapshot", client, agent, "GET /pretest");
        return (StatusCode::NOT_FOUND, "Not in the current snapshot").into_response();
    };
    // The lookup ends within 43 s, as every step has its own deadline. `BACKSTOP` (55 s)
    // bounds the whole request from its start, including a cold start's wait for the first
    // capture. A lookup still running then keeps going in its own task and caches its result.
    let remaining = pretest::BACKSTOP.saturating_sub(started.elapsed());
    let Ok(lookup) = tokio::time::timeout(remaining, state.pretest.lookup(submission)).await else {
        tracing::warn!(
            outcome = "timeout",
            duration_ms = started.elapsed().as_millis(),
            client,
            agent,
            "GET /pretest"
        );
        return (StatusCode::GATEWAY_TIMEOUT, "Pretest lookup timed out").into_response();
    };
    let duration_ms = started.elapsed().as_millis();
    let outcome = match &lookup.outcome {
        Outcome::Checked(result) if result.pretest_dir.is_some() => "found",
        Outcome::Checked(_) => "none",
        Outcome::Moved => "moved",
        Outcome::Failed => "error",
        Outcome::Busy => "busy",
    };
    // Only outcome, timing and a coarse error kind: which package a client looks at, server
    // replies and paths are not logged.
    let error = lookup.error.map(|kind| kind.to_string());
    let mdtm_offset_s = lookup.mdtm_offset_s;
    let (cached, shared) = (lookup.cached, lookup.shared);
    match lookup.outcome {
        Outcome::Failed | Outcome::Busy => tracing::warn!(
            outcome,
            duration_ms,
            cached,
            shared,
            mdtm_offset_s,
            error,
            client,
            agent,
            "GET /pretest"
        ),
        _ => tracing::info!(
            outcome,
            duration_ms,
            cached,
            shared,
            mdtm_offset_s,
            client,
            agent,
            "GET /pretest"
        ),
    }
    match lookup.outcome {
        Outcome::Checked(result) => Json(result).into_response(),
        Outcome::Moved => Json(PretestResult::NONE).into_response(),
        Outcome::Failed => (StatusCode::BAD_GATEWAY, "Pretest lookup failed").into_response(),
        Outcome::Busy => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
            "Pretest lookups are busy",
        )
            .into_response(),
    }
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

fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build the Tokio runtime");
    runtime.block_on(run());
    // Don't wait for blocking FTP tasks (e.g. a pretest MDTM) still running on shutdown.
    runtime.shutdown_timeout(Duration::from_secs(1));
}

async fn run() {
    // RUST_LOG takes a level (e.g. `debug`) or per-target directives
    // (e.g. `cransubs=debug,hyper=info`); the default is INFO.
    let log_filter = std::env::var("RUST_LOG").ok();
    let targets = log_filter
        .as_deref()
        .and_then(|filter| Targets::from_str(filter).ok());
    let invalid_log_filter = log_filter.filter(|_| targets.is_none());
    // `Targets` is the only filter: a `fmt()` subscriber would cap the level at INFO.
    tracing_subscriber::registry()
        .with(fmt::layer().with_ansi(std::io::stdout().is_terminal()))
        .with(targets.unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO)))
        .init();
    if let Some(filter) = invalid_log_filter {
        tracing::warn!("Ignoring invalid RUST_LOG={filter:?}");
    }

    let port: u16 = env_or("PORT", DEFAULT_PORT);
    let ttl = Duration::from_secs(env_or("CACHE_TTL_SECONDS", DEFAULT_CACHE_TTL_SECONDS));
    let enrichment_ttl = Duration::from_secs(env_or(
        "ENRICHMENT_TTL_SECONDS",
        DEFAULT_ENRICHMENT_TTL_SECONDS,
    ));

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_mins(1))
        .build()
        .expect("Failed to build the HTTP client");

    let cache = SnapshotCache::new(cache::Config {
        ttl,
        retry_backoff: RETRY_BACKOFF,
        cold_start_wait: COLD_START_WAIT,
    });
    let enrichment = EnrichmentCache::new(
        cran::Config {
            ttl: enrichment_ttl,
            retry_backoff: ENRICHMENT_RETRY_BACKOFF,
        },
        client.clone(),
    );
    let state = Arc::new(AppState {
        cache: Arc::clone(&cache),
        enrichment: Arc::clone(&enrichment),
        pretest: Pretest::new(client),
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/snap", get(snap))
        .route("/pretest/{pkg_name}/{pkg_version}", get(pretest))
        .layer(CompressionLayer::new())
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = ("0.0.0.0", port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|err| panic!("Failed to bind to port {port}: {err}"));

    tracing::info!(
        "Listening on 0.0.0.0:{port} (cache TTL {ttl:?}, enrichment TTL {enrichment_ttl:?})"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown({
            let cache = Arc::clone(&cache);
            let enrichment = Arc::clone(&enrichment);
            async move {
                shutdown_signal().await;
                // Unblock requests waiting for a first capture, and let the runtime exit
                // without waiting for the blocking FTP tasks.
                cache.abort_refresh();
                enrichment.abort_refresh();
            }
        })
        .await
        .expect("Server error");

    cache.abort_refresh();
    enrichment.abort_refresh();
    cache.log_counters();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn health_is_plain_ok() {
        assert_eq!(health().await, "ok");
    }
}
