//! A lazily refreshed, stale-while-revalidate cache of the CRAN snapshot.
//!
//! Requests never wait for a refresh, except before the first successful capture (cold
//! start), when they wait for the in-flight capture for at most `cold_start_wait`. Refreshes
//! are only started by requests, so there is no CRAN traffic while nobody visits.

use crate::{
    client::{Client, ClientCounters},
    snapshot::Snapshot,
};
use std::{
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::watch, task::AbortHandle};

/// Aborts a spawned background refresh, e.g. on shutdown.
#[derive(Clone, Debug, Default)]
pub struct Abort(Arc<OnceLock<AbortHandle>>);

impl Abort {
    /// Spawns `task`, to be aborted by `abort`.
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(task);
        let _ = self.0.set(handle.abort_handle());
    }

    pub fn abort(&self) {
        if let Some(handle) = self.0.get() {
            handle.abort();
        }
    }
}

pub struct Config {
    /// How long a captured snapshot counts as fresh.
    pub ttl: Duration,
    /// How long to wait after a failed capture before trying again.
    pub retry_backoff: Duration,
    /// How long a request waits for the first capture.
    pub cold_start_wait: Duration,
}

pub struct SnapshotCache {
    config: Config,
    client: reqwest::Client,
    state: watch::Sender<State>,
    counters: Counters,
}

/// How a request was answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Served {
    /// The snapshot was fresh.
    Cache,
    /// The snapshot was stale, and a refresh is running or backing off after a failure.
    Stale,
    /// Nothing had been captured yet, so the request waited for the first capture.
    ColdStart,
}

impl fmt::Display for Served {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Served::Cache => "cache",
            Served::Stale => "stale",
            Served::ColdStart => "cold_start",
        })
    }
}

/// The result of `SnapshotCache::get`.
pub struct Lookup {
    pub snapshot: Arc<Snapshot>,
    pub served: Served,
    /// Age of `snapshot`; `None` if no capture has succeeded yet.
    pub age: Option<Duration>,
}

/// Usage counters since process start.
#[derive(Default)]
struct Counters {
    snap_requests: AtomicU64,
    captures: AtomicU64,
    failed_captures: AtomicU64,
    /// `/snap` and `/pretest` requests per client class.
    clients: ClientCounters,
}

struct State {
    snapshot: Arc<Snapshot>,
    /// When `snapshot` was captured; `None` until the first capture succeeds.
    captured_at: Option<Instant>,
    /// When the most recent capture failed, if it failed.
    failed_at: Option<Instant>,
    /// The in-flight capture, if any. At most one capture runs at a time.
    refresh: Option<Abort>,
}

impl State {
    fn should_refresh(&self, config: &Config, now: Instant) -> bool {
        let stale = self
            .captured_at
            .is_none_or(|t| now.duration_since(t) >= config.ttl);
        let backing_off = self
            .failed_at
            .is_some_and(|t| now.duration_since(t) < config.retry_backoff);
        self.refresh.is_none() && stale && !backing_off
    }
}

impl SnapshotCache {
    pub fn new(config: Config, client: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            config,
            client,
            state: watch::Sender::new(State {
                snapshot: Arc::new(Snapshot::empty()),
                captured_at: None,
                failed_at: None,
                refresh: None,
            }),
            counters: Counters::default(),
        })
    }

    pub fn ttl(&self) -> Duration {
        self.config.ttl
    }

    /// Returns the current snapshot and starts a background refresh if it is stale.
    pub async fn get(self: &Arc<Self>) -> Lookup {
        self.counters.snap_requests.fetch_add(1, Ordering::Relaxed);
        self.get_uncounted().await
    }

    /// Like `get`, but not counted as a `/snap` request.
    pub async fn get_uncounted(self: &Arc<Self>) -> Lookup {
        self.refresh_if_stale();

        let mut rx = self.state.subscribe();
        let cold = rx.borrow().captured_at.is_none();
        if cold {
            let first_capture_done =
                rx.wait_for(|s| s.captured_at.is_some() || s.refresh.is_none());
            if tokio::time::timeout(self.config.cold_start_wait, first_capture_done)
                .await
                .is_err()
            {
                tracing::warn!("First capture still running; answering without a snapshot");
            }
        }

        let state = self.state.borrow();
        let age = state.captured_at.map(|t| t.elapsed());
        let served = if cold {
            Served::ColdStart
        } else if age.is_some_and(|age| age >= self.config.ttl) {
            Served::Stale
        } else {
            Served::Cache
        };
        Lookup {
            snapshot: Arc::clone(&state.snapshot),
            served,
            age,
        }
    }

    /// Counts a `/snap` or `/pretest` request from `client`.
    pub fn record_client(&self, client: Client) {
        self.counters.clients.record(client);
    }

    /// Logs the usage counters.
    pub fn log_counters(&self) {
        let c = &self.counters;
        tracing::info!(
            snap_requests = c.snap_requests.load(Ordering::Relaxed),
            captures = c.captures.load(Ordering::Relaxed),
            failed_captures = c.failed_captures.load(Ordering::Relaxed),
            client_site = c.clients.get(Client::Site),
            client_dev = c.clients.get(Client::Dev),
            client_browser = c.clients.get(Client::Browser),
            client_other_origin = c.clients.get(Client::OtherOrigin),
            client_script = c.clients.get(Client::Script),
            "Usage since start"
        );
    }

    /// Aborts the in-flight capture, if any (used on shutdown).
    pub fn abort_refresh(&self) {
        if let Some(abort) = &self.state.borrow().refresh {
            abort.abort();
        }
    }

    fn refresh_if_stale(self: &Arc<Self>) {
        let now = Instant::now();
        let mut started = None;
        // Check and claim the refresh slot atomically, so only one capture starts.
        self.state.send_if_modified(|s| {
            if !s.should_refresh(&self.config, now) {
                return false;
            }
            let abort = Abort::default();
            s.refresh = Some(abort.clone());
            started = Some(abort);
            true
        });
        if let Some(abort) = started {
            abort.spawn(Arc::clone(self).refresh());
        }
    }

    async fn refresh(self: Arc<Self>) {
        // Releases the refresh slot even if this task panics or is cancelled.
        let mut guard = RefreshGuard {
            state: &self.state,
            finished: false,
        };

        tracing::info!("Capture started");
        let started = Instant::now();
        let result = Snapshot::capture(&self.client).await;
        let now = Instant::now();
        let duration_ms = now.duration_since(started).as_millis();

        self.counters.captures.fetch_add(1, Ordering::Relaxed);
        match &result {
            Ok(snapshot) => tracing::info!(
                duration_ms,
                submissions = snapshot.submission_count(),
                "Capture succeeded"
            ),
            Err(err) => {
                self.counters
                    .failed_captures
                    .fetch_add(1, Ordering::Relaxed);
                tracing::error!(duration_ms, error = format!("{err:#}"), "Capture failed");
            }
        }

        self.state.send_modify(|s| {
            s.refresh = None;
            match result {
                Ok(snapshot) => {
                    s.snapshot = Arc::new(snapshot);
                    s.captured_at = Some(now);
                    s.failed_at = None;
                }
                Err(_) => s.failed_at = Some(now),
            }
        });
        guard.finished = true;
        self.log_counters();
    }
}

/// Clears the refresh slot if `SnapshotCache::refresh` ends without finishing (panic or
/// cancellation), counting that as a failed capture.
struct RefreshGuard<'a> {
    state: &'a watch::Sender<State>,
    finished: bool,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.state.send_modify(|s| {
                s.refresh = None;
                s.failed_at = Some(Instant::now());
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: Config = Config {
        ttl: Duration::from_mins(5),
        retry_backoff: Duration::from_secs(30),
        cold_start_wait: Duration::from_mins(1),
    };

    fn state(captured_ago: Option<u64>, failed_ago: Option<u64>, now: Instant) -> State {
        let ago = |secs| now.checked_sub(Duration::from_secs(secs)).unwrap();
        State {
            snapshot: Arc::new(Snapshot::empty()),
            captured_at: captured_ago.map(ago),
            failed_at: failed_ago.map(ago),
            refresh: None,
        }
    }

    #[test]
    fn refreshes_only_when_stale_idle_and_not_backing_off() {
        let now = Instant::now() + Duration::from_hours(1);
        assert!(state(None, None, now).should_refresh(&CONFIG, now));
        assert!(!state(Some(10), None, now).should_refresh(&CONFIG, now));
        assert!(state(Some(300), None, now).should_refresh(&CONFIG, now));
        // recent failure: back off, both on cold start and with stale data
        assert!(!state(None, Some(5), now).should_refresh(&CONFIG, now));
        assert!(!state(Some(400), Some(5), now).should_refresh(&CONFIG, now));
        assert!(state(Some(400), Some(31), now).should_refresh(&CONFIG, now));
        // a capture is already running
        let mut running = state(None, None, now);
        running.refresh = Some(Abort::default());
        assert!(!running.should_refresh(&CONFIG, now));
    }
}
