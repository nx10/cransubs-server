//! Finding a submission's win-builder pretest results.
//!
//! win-builder names each pretest dir `<pkg>_<ver>_<YYYYMMDD_HHMMSS>`, after the tarball's
//! mtime. The listing only has minute precision, so the exact mtime comes from the tarball's
//! `Last-Modified`. Since about 2026-12-08 15:00Z the name uses UTC (RcensusPkg, modified at
//! 21:41:31Z on 2026-12-15, has `RcensusPkg_0.1.6_20261215_214131`); before, it used Vienna
//! local time with DST (gpcimcmc, modified at 15:34:10Z on 2026-08-21, i.e. 17:34:10 CEST,
//! has `gpcimcmc_0.1.0_20260821_173410`). Both names are tried, UTC first.

use crate::snapshot::Submission;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use chrono_tz::Europe::Vienna;
use reqwest::{StatusCode, Url, header};
use serde::Serialize;
use std::{
    collections::HashMap,
    fmt, io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

const PRETEST_BASE_URL: &str = "https://win-builder.r-project.org/incoming_pretest/";
/// How many lookups run at once (each is up to five HEAD requests, in four rounds).
const MAX_CONCURRENT_LOOKUPS: usize = 2;
/// How many lookup tasks may be queued or running; beyond that, requests get `Busy` at once.
const MAX_LOOKUP_TASKS: usize = 8;
/// How long a lookup waits for a free slot before giving up.
const PERMIT_WAIT: Duration = Duration::from_secs(5);
/// Timeout of each `HEAD`. Up to four rounds run one after another: the tarball on CRAN, the
/// two candidate pretest dirs, then `Windows/` and `Debian/` together.
const HEAD_TIMEOUT: Duration = Duration::from_secs(6);
/// The longest a lookup can take: slot wait + four HEAD rounds, 5 + 4 * 6 = 29 s.
const WORST_CASE: Duration =
    Duration::from_secs(PERMIT_WAIT.as_secs() + 4 * HEAD_TIMEOUT.as_secs());
/// How long a `/pretest` request may take in all, from its start (including a cold start's
/// wait for the first capture), below the clients' 60 s timeout. A lookup still running then
/// keeps going and caches its result.
pub const BACKSTOP: Duration = Duration::from_secs(55);
const _: () = assert!(WORST_CASE.as_secs() < BACKSTOP.as_secs());
/// A pretest may still be running, so "no dir yet" (or a dir without both `Windows/` and
/// `Debian/`) is only cached briefly.
const NOT_FOUND_TTL: Duration = Duration::from_mins(5);
/// The tarball was moved to another folder; the next snapshot will show where.
const MOVED_TTL: Duration = Duration::from_secs(60);
/// Errors are cached too, so clients cannot drive unlimited requests to CRAN.
const ERROR_TTL: Duration = Duration::from_secs(30);
/// All slots were busy; retrying right away would not help.
const BUSY_TTL: Duration = Duration::from_secs(5);
/// The cache size limit (the process rarely lives long enough to reach it).
const MAX_CACHE_ENTRIES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PretestResult {
    pub pretest_dir: Option<String>,
    pub windows: bool,
    pub debian: bool,
}

impl PretestResult {
    pub const NONE: PretestResult = PretestResult {
        pretest_dir: None,
        windows: false,
        debian: false,
    };
}

/// The result of a lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The dir was checked; `pretest_dir` is `None` if it does not exist (yet).
    Checked(PretestResult),
    /// The tarball is gone from the snapshot's folder (404): it was moved since the capture.
    Moved,
    /// CRAN or win-builder failed or timed out.
    Failed,
    /// Too many lookups were queued, or the slots stayed busy for `PERMIT_WAIT`.
    Busy,
}

impl Outcome {
    /// How long this outcome is cached; `None` for "forever".
    fn ttl(&self) -> Option<Duration> {
        match self {
            Outcome::Checked(PretestResult {
                pretest_dir: Some(_),
                windows: true,
                debian: true,
            }) => None,
            Outcome::Checked(_) => Some(NOT_FOUND_TTL),
            Outcome::Moved => Some(MOVED_TTL),
            Outcome::Failed => Some(ERROR_TTL),
            Outcome::Busy => Some(BUSY_TTL),
        }
    }
}

/// What went wrong in a failed lookup, coarse enough to log without server replies or paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Timeout,
    /// Connection refused, host or network unreachable, or DNS failure.
    Connect,
    /// Other I/O errors: reset, unexpected EOF, broken pipe, ...
    Io,
    Http(u16),
    Other,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorKind::Timeout => f.write_str("timeout"),
            ErrorKind::Connect => f.write_str("connect"),
            ErrorKind::Io => f.write_str("io"),
            ErrorKind::Http(status) => write!(f, "http({status})"),
            ErrorKind::Other => f.write_str("other"),
        }
    }
}

impl ErrorKind {
    fn of(err: &anyhow::Error) -> Self {
        fn io_kind(err: &io::Error) -> ErrorKind {
            match err.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ErrorKind::Timeout,
                io::ErrorKind::ConnectionRefused
                | io::ErrorKind::HostUnreachable
                | io::ErrorKind::NetworkUnreachable
                | io::ErrorKind::AddrNotAvailable => ErrorKind::Connect,
                _ => ErrorKind::Io,
            }
        }
        for cause in err.chain() {
            if let Some(err) = cause.downcast_ref::<reqwest::Error>() {
                return if err.is_timeout() {
                    ErrorKind::Timeout
                } else if err.is_connect() {
                    ErrorKind::Connect
                } else if let Some(status) = err.status() {
                    ErrorKind::Http(status.as_u16())
                } else {
                    ErrorKind::Other
                };
            }
            if let Some(HttpStatus(status)) = cause.downcast_ref() {
                return ErrorKind::Http(status.as_u16());
            }
            if cause.is::<tokio::time::error::Elapsed>() {
                return ErrorKind::Timeout;
            }
            if let Some(err) = cause.downcast_ref::<io::Error>() {
                return io_kind(err);
            }
        }
        ErrorKind::Other
    }
}

/// An unexpected HTTP status from CRAN or win-builder.
#[derive(Debug)]
struct HttpStatus(StatusCode);

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HEAD returned {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

/// How a lookup was answered.
#[derive(Clone, Debug)]
pub struct Lookup {
    pub outcome: Outcome,
    pub cached: bool,
    /// Answered by joining another request's lookup.
    pub shared: bool,
    /// `Last-Modified` minus the snapshot's minute-precision `file_time`, in seconds.
    /// Should be within 0..60; `None` if cached or unknown.
    pub mtime_offset_s: Option<i64>,
    /// What went wrong, for a fresh `Outcome::Failed`.
    pub error: Option<ErrorKind>,
}

impl Lookup {
    fn new(outcome: Outcome) -> Self {
        Lookup {
            outcome,
            cached: false,
            shared: false,
            mtime_offset_s: None,
            error: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    pkg_name: String,
    pkg_version: String,
    folder: String,
    file_time: DateTime<Utc>,
}

impl Key {
    fn new(submission: &Submission) -> Self {
        Key {
            pkg_name: submission.pkg_name.clone(),
            pkg_version: submission.pkg_version.clone(),
            folder: submission.folder.clone(),
            file_time: submission.file_time,
        }
    }
}

struct Cached {
    outcome: Outcome,
    at: Instant,
}

impl Cached {
    fn is_valid(&self, now: Instant) -> bool {
        self.outcome
            .ttl()
            .is_none_or(|ttl| now.duration_since(self.at) < ttl)
    }

    fn is_hit(&self) -> bool {
        self.outcome.ttl().is_none()
    }
}

/// Inserts into a cache bounded by `MAX_CACHE_ENTRIES`. To make room, expired entries are
/// dropped first, then the oldest negative entry, and the oldest hit only if all are hits.
fn insert(cache: &mut HashMap<Key, Cached>, key: Key, cached: Cached) {
    if !cache.contains_key(&key) && cache.len() >= MAX_CACHE_ENTRIES {
        cache.retain(|_, c| c.is_valid(cached.at));
        if cache.len() >= MAX_CACHE_ENTRIES {
            let oldest = |hits: bool| {
                cache
                    .iter()
                    .filter(|(_, c)| hits || !c.is_hit())
                    .min_by_key(|(_, c)| c.at)
                    .map(|(k, _)| k.clone())
            };
            if let Some(oldest) = oldest(false).or_else(|| oldest(true)) {
                cache.remove(&oldest);
            }
        }
    }
    cache.insert(key, cached);
}

type InFlight = HashMap<Key, watch::Receiver<Option<Lookup>>>;

/// A stand-in for `Pretest::fetch` in tests.
#[cfg(test)]
type FakeFetch =
    Arc<dyn Fn(Submission) -> std::pin::Pin<Box<dyn Future<Output = Lookup> + Send>> + Send + Sync>;

pub struct Pretest {
    client: reqwest::Client,
    base_url: Url,
    /// Lookups doing network requests (`MAX_CONCURRENT_LOOKUPS`).
    permits: Arc<Semaphore>,
    /// Lookup tasks, queued or running (`MAX_LOOKUP_TASKS`).
    tasks: Arc<Semaphore>,
    cache: Mutex<HashMap<Key, Cached>>,
    /// Running lookups, so concurrent requests for the same key share one.
    in_flight: Mutex<InFlight>,
    #[cfg(test)]
    fake_fetch: Option<FakeFetch>,
}

/// Removes a lookup from `Pretest::in_flight` if its task ends without doing so (a panic).
struct InFlightGuard<'a> {
    in_flight: &'a Mutex<InFlight>,
    key: &'a Key,
    armed: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            lock(self.in_flight).remove(self.key);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pretest {
    pub fn new(client: reqwest::Client) -> Arc<Self> {
        Arc::new(Pretest {
            client,
            base_url: Url::parse(PRETEST_BASE_URL).expect("valid base URL"),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_LOOKUPS)),
            tasks: Arc::new(Semaphore::new(MAX_LOOKUP_TASKS)),
            cache: Mutex::default(),
            in_flight: Mutex::default(),
            #[cfg(test)]
            fake_fetch: None,
        })
    }

    /// Looks up the pretest dir of `submission`, from the cache if possible.
    ///
    /// The lookup runs in its own task, which caches its result even if this future is
    /// dropped (client disconnect, `BACKSTOP`); requests for the same key share it (`shared`).
    /// It ends within `WORST_CASE`, as every network step has its own deadline. If
    /// `MAX_LOOKUP_TASKS` are already queued or running, the answer is `Busy` right away.
    pub async fn lookup(self: &Arc<Self>, submission: &Submission) -> Lookup {
        let key = Key::new(submission);
        let (mut rx, shared) = {
            // Checking the cache under the `in_flight` lock cannot miss a lookup that just
            // finished: a lookup caches its result and leaves `in_flight` under this lock.
            let mut in_flight = lock(&self.in_flight);
            if let Some(outcome) = self.cached(&key) {
                return Lookup {
                    cached: true,
                    ..Lookup::new(outcome)
                };
            }
            if let Some(rx) = in_flight.get(&key) {
                (rx.clone(), true)
            } else {
                let Ok(task_permit) = Arc::clone(&self.tasks).try_acquire_owned() else {
                    let busy = Cached {
                        outcome: Outcome::Busy,
                        at: Instant::now(),
                    };
                    insert(&mut lock(&self.cache), key, busy);
                    return Lookup::new(Outcome::Busy);
                };
                let (tx, rx) = watch::channel(None);
                in_flight.insert(key.clone(), rx.clone());
                tokio::spawn(Arc::clone(self).run(key, submission.clone(), tx, task_permit));
                (rx, false)
            }
        };
        let lookup = match rx.wait_for(Option::is_some).await {
            Ok(lookup) => lookup
                .clone()
                .unwrap_or_else(|| Lookup::new(Outcome::Failed)),
            // The task panicked.
            Err(_) => Lookup::new(Outcome::Failed),
        };
        if shared {
            // The task's own details are reported once, by the request that started it.
            Lookup {
                shared: true,
                ..Lookup::new(lookup.outcome)
            }
        } else {
            lookup
        }
    }

    async fn run(
        self: Arc<Self>,
        key: Key,
        submission: Submission,
        tx: watch::Sender<Option<Lookup>>,
        _task_permit: OwnedSemaphorePermit,
    ) {
        let mut guard = InFlightGuard {
            in_flight: &self.in_flight,
            key: &key,
            armed: true,
        };
        let lookup = self.fetch_any(&submission).await;
        {
            // Cache the result and leave `in_flight` at once (see `lookup`), before sending,
            // so a request arriving now gets the cached result.
            let mut in_flight = lock(&self.in_flight);
            let cached = Cached {
                outcome: lookup.outcome.clone(),
                at: Instant::now(),
            };
            insert(&mut lock(&self.cache), key.clone(), cached);
            in_flight.remove(&key);
            guard.armed = false;
        }
        let _ = tx.send(Some(lookup));
    }

    async fn fetch_any(&self, submission: &Submission) -> Lookup {
        #[cfg(test)]
        if let Some(fake) = &self.fake_fetch {
            return fake(submission.clone()).await;
        }
        self.fetch(submission).await
    }

    async fn fetch(&self, submission: &Submission) -> Lookup {
        let permit = match tokio::time::timeout(
            PERMIT_WAIT,
            Arc::clone(&self.permits).acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) | Err(_) => return Lookup::new(Outcome::Busy),
        };

        let mut mtime_offset_s = None;
        let result: Result<Outcome> = async {
            let Some(mtime) = self.last_modified(submission.url()).await? else {
                return Ok(Outcome::Moved);
            };
            mtime_offset_s = Some((mtime - submission.file_time).num_seconds());
            let result = self
                .find(&submission.pkg_name, &submission.pkg_version, mtime)
                .await?;
            Ok(Outcome::Checked(result))
        }
        .await;
        drop(permit);

        match result {
            Ok(outcome) => Lookup {
                mtime_offset_s,
                ..Lookup::new(outcome)
            },
            Err(err) => {
                // The full error may contain paths, so it is only logged at debug level.
                tracing::debug!("Pretest lookup failed: {err:#}");
                Lookup {
                    mtime_offset_s,
                    error: Some(ErrorKind::of(&err)),
                    ..Lookup::new(Outcome::Failed)
                }
            }
        }
    }

    fn cached(&self, key: &Key) -> Option<Outcome> {
        lock(&self.cache)
            .get(key)
            .filter(|cached| cached.is_valid(Instant::now()))
            .map(|cached| cached.outcome.clone())
    }

    /// `HEAD url`: its `Last-Modified`, or `None` for 404.
    async fn last_modified(&self, url: Url) -> Result<Option<DateTime<Utc>>> {
        let response = self.client.head(url).timeout(HEAD_TIMEOUT).send().await?;
        match response.status() {
            status if status.is_success() => {}
            StatusCode::NOT_FOUND => return Ok(None),
            status => return Err(HttpStatus(status).into()),
        }
        let value = response
            .headers()
            .get(header::LAST_MODIFIED)
            .context("no Last-Modified")?;
        let value = value.to_str().context("unreadable Last-Modified")?;
        parse_http_date(value).map(Some)
    }

    /// Checks the pretest dir for a tarball modified at `mtime`, then its `Windows/` and
    /// `Debian/`.
    async fn find(&self, pkg: &str, ver: &str, mtime: DateTime<Utc>) -> Result<PretestResult> {
        let mut found = None;
        for dir in pretest_dir_names(pkg, ver, mtime) {
            if self.exists(self.dir_url(&[&dir])).await? {
                found = Some(dir);
                break;
            }
        }
        let Some(dir) = found else {
            return Ok(PretestResult::NONE);
        };
        let (windows, debian) = tokio::try_join!(
            self.exists(self.dir_url(&[&dir, "Windows"])),
            self.exists(self.dir_url(&[&dir, "Debian"])),
        )?;
        Ok(PretestResult {
            pretest_dir: Some(dir),
            windows,
            debian,
        })
    }

    /// `<base>/<segments...>/`, with the segments percent-encoded.
    fn dir_url(&self, segments: &[&str]) -> Url {
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .expect("base URL has a path")
            .pop_if_empty()
            .extend(segments)
            .push("");
        url
    }

    /// `HEAD url`: `true` for 2xx, `false` for 404, an error otherwise.
    async fn exists(&self, url: Url) -> Result<bool> {
        let response = self.client.head(url).timeout(HEAD_TIMEOUT).send().await?;
        match response.status() {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            status => Err(HttpStatus(status).into()),
        }
    }
}

/// Parses an HTTP date like `Tue, 15 Dec 2026 21:41:31 GMT`.
fn parse_http_date(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc2822(value)
        .map(|t| t.with_timezone(&Utc))
        .context("unparsable Last-Modified")
}

/// The candidate pretest dir names for a tarball modified at `mtime`: that instant in UTC
/// (current naming), then in Vienna local time with DST (until about 2026-12-08).
fn pretest_dir_names(pkg: &str, ver: &str, mtime: DateTime<Utc>) -> [String; 2] {
    const FORMAT: &str = "%Y%m%d_%H%M%S";
    [
        format!("{pkg}_{ver}_{}", mtime.format(FORMAT)),
        format!(
            "{pkg}_{ver}_{}",
            mtime.with_timezone(&Vienna).format(FORMAT)
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// The older, Vienna-time candidate.
    fn pretest_dir_name(pkg: &str, ver: &str, mtime: DateTime<Utc>) -> String {
        let [_, vienna] = pretest_dir_names(pkg, ver, mtime);
        vienna
    }

    #[test]
    fn current_dir_names_use_utc() {
        // Verified on win-builder (2026-12-22): Last-Modified 21:41:31Z and 10:40:12Z.
        let [name, _] = pretest_dir_names("RcensusPkg", "0.1.6", utc("2026-12-15T21:41:31Z"));
        assert_eq!(name, "RcensusPkg_0.1.6_20261215_214131");
        let [name, _] = pretest_dir_names("frailtypack", "3.9.1", utc("2026-12-21T10:40:12Z"));
        assert_eq!(name, "frailtypack_3.9.1_20261221_104012");
    }

    #[test]
    fn old_dir_name_in_winter_is_one_hour_after_utc() {
        // Verified: DemogAnr_0.3.0_20261120_091359 (CET = UTC+1).
        assert_eq!(
            pretest_dir_name("DemogAnr", "0.3.0", utc("2026-11-20T08:13:59Z")),
            "DemogAnr_0.3.0_20261120_091359"
        );
    }

    #[test]
    fn old_dir_name_in_summer_is_two_hours_after_utc() {
        // Verified: 15:34:10Z is 17:34:10 CEST.
        assert_eq!(
            pretest_dir_name("gpcimcmc", "0.1.0", utc("2026-08-21T15:34:10Z")),
            "gpcimcmc_0.1.0_20260821_173410"
        );
    }

    #[test]
    fn dir_name_from_last_modified() {
        let mtime = parse_http_date("Tue, 15 Dec 2026 21:41:31 GMT").unwrap();
        assert_eq!(mtime, utc("2026-12-15T21:41:31Z"));
        assert_eq!(
            pretest_dir_names("RcensusPkg", "0.1.6", mtime),
            [
                "RcensusPkg_0.1.6_20261215_214131",
                "RcensusPkg_0.1.6_20261215_224131"
            ]
        );
        let summer = parse_http_date("Sun, 14 Jun 2026 06:30:14 GMT").unwrap();
        assert_eq!(
            pretest_dir_name("ACEP", "1.0", summer),
            "ACEP_1.0_20260614_083014"
        );
        assert!(parse_http_date("yesterday").is_err());
    }

    #[test]
    fn old_dir_name_follows_vienna_dst_transitions() {
        // Spring forward on 2026-03-29 at 01:00Z (02:00 CET -> 03:00 CEST).
        assert_eq!(
            pretest_dir_name("p", "1", utc("2026-03-29T00:59:59Z")),
            "p_1_20260329_015959"
        );
        assert_eq!(
            pretest_dir_name("p", "1", utc("2026-03-29T01:00:00Z")),
            "p_1_20260329_030000"
        );
        // Fall back on 2026-10-25 at 01:00Z (03:00 CEST -> 02:00 CET).
        assert_eq!(
            pretest_dir_name("p", "1", utc("2026-10-25T00:59:59Z")),
            "p_1_20261025_025959"
        );
        assert_eq!(
            pretest_dir_name("p", "1", utc("2026-10-25T01:00:00Z")),
            "p_1_20261025_020000"
        );
        // Crossing midnight and the year.
        assert_eq!(
            pretest_dir_name("a.b", "1.0-2", utc("2026-12-31T22:30:05Z")),
            "a.b_1.0-2_20261231_233005"
        );
        assert_eq!(
            pretest_dir_name("p", "1", utc("2026-06-30T22:30:00Z")),
            "p_1_20260701_003000"
        );
    }

    #[test]
    fn last_modified_agrees_with_listing_time() {
        // RcensusPkg is listed at 2026-12-15 22:41 (Vienna), Last-Modified 21:41:31Z.
        let listed = chrono::NaiveDateTime::parse_from_str("2026-12-15 22:41", "%Y-%m-%d %H:%M");
        let file_time = crate::snapshot::vienna_to_utc(listed.unwrap());
        let offset = utc("2026-12-15T21:41:31Z") - file_time;
        assert_eq!(offset.num_seconds(), 31);
    }

    #[test]
    fn dir_urls_are_percent_encoded_with_trailing_slash() {
        let pretest = Pretest::new(reqwest::Client::new());
        assert_eq!(
            pretest
                .dir_url(&["DemogAnr_0.3.0_20261120_091359"])
                .as_str(),
            "https://win-builder.r-project.org/incoming_pretest/DemogAnr_0.3.0_20261120_091359/"
        );
        assert_eq!(
            pretest.dir_url(&["a b", "Windows"]).as_str(),
            "https://win-builder.r-project.org/incoming_pretest/a%20b/Windows/"
        );
    }

    fn hit() -> Outcome {
        Outcome::Checked(PretestResult {
            pretest_dir: Some("x".to_owned()),
            windows: true,
            debian: true,
        })
    }

    #[test]
    fn outcomes_expire_by_kind() {
        let now = Instant::now() + Duration::from_hours(25);
        let cached = |outcome: Outcome, secs| Cached {
            outcome,
            at: now.checked_sub(Duration::from_secs(secs)).unwrap(),
        };
        let none = || Outcome::Checked(PretestResult::NONE);
        assert!(cached(none(), 60).is_valid(now));
        assert!(!cached(none(), 5 * 60).is_valid(now));
        assert!(cached(Outcome::Moved, 59).is_valid(now));
        assert!(!cached(Outcome::Moved, 60).is_valid(now));
        assert!(cached(Outcome::Failed, 29).is_valid(now));
        assert!(!cached(Outcome::Failed, 30).is_valid(now));
        assert!(cached(Outcome::Busy, 4).is_valid(now));
        assert!(!cached(Outcome::Busy, 5).is_valid(now));
        assert!(cached(hit(), 24 * 3600).is_valid(now));
        // The dir exists but a subfolder is missing: the pretest may still be running.
        for (windows, debian) in [(true, false), (false, true), (false, false)] {
            let partial = || {
                Outcome::Checked(PretestResult {
                    pretest_dir: Some("x".to_owned()),
                    windows,
                    debian,
                })
            };
            assert!(cached(partial(), 60).is_valid(now));
            assert!(!cached(partial(), 5 * 60).is_valid(now));
            assert!(!cached(partial(), 0).is_hit());
        }
    }

    fn key(i: usize) -> Key {
        Key {
            pkg_name: format!("p{i}"),
            pkg_version: "1".to_owned(),
            folder: String::new(),
            file_time: DateTime::UNIX_EPOCH,
        }
    }

    /// A full cache of alternating hits and errors; entry `i` was inserted `i` ms after `t0`.
    fn full_cache(t0: Instant, outcome: impl Fn(usize) -> Outcome) -> HashMap<Key, Cached> {
        (0..MAX_CACHE_ENTRIES)
            .map(|i| {
                let at = t0 + Duration::from_millis(i as u64);
                (
                    key(i),
                    Cached {
                        outcome: outcome(i),
                        at,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn full_cache_evicts_expired_then_oldest_negative_then_oldest_hit() {
        let t0 = Instant::now();
        let now = t0 + Duration::from_secs(1);
        let new = || Cached {
            outcome: hit(),
            at: now,
        };
        let alternating = |i: usize| {
            if i.is_multiple_of(2) {
                hit()
            } else {
                Outcome::Failed
            }
        };

        // Only the oldest negative goes.
        let mut cache = full_cache(t0, alternating);
        insert(&mut cache, key(MAX_CACHE_ENTRIES), new());
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(!cache.contains_key(&key(1)));
        assert!(cache.contains_key(&key(0)) && cache.contains_key(&key(3)));

        // Expired entries go first (all errors, after ERROR_TTL).
        let mut cache = full_cache(t0, alternating);
        let later = Cached {
            outcome: hit(),
            at: t0 + ERROR_TTL + Duration::from_secs(5),
        };
        insert(&mut cache, key(MAX_CACHE_ENTRIES), later);
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES / 2 + 1);
        assert!(cache.values().all(Cached::is_hit));

        // Only hits: the oldest hit goes.
        let mut cache = full_cache(t0, |_| hit());
        insert(&mut cache, key(MAX_CACHE_ENTRIES), new());
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(!cache.contains_key(&key(0)));

        // Replacing an existing key evicts nothing.
        let mut cache = full_cache(t0, alternating);
        insert(&mut cache, key(5), new());
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        assert!(cache.contains_key(&key(1)));
    }

    #[test]
    fn worst_case_is_below_the_backstop() {
        assert_eq!(WORST_CASE, Duration::from_secs(29));
        assert!(WORST_CASE < BACKSTOP);
        assert!(BACKSTOP < Duration::from_secs(60));
    }

    #[test]
    fn errors_map_to_coarse_kinds() {
        let kind = |err: anyhow::Error| ErrorKind::of(&err);
        assert_eq!(
            kind(anyhow::Error::from(HttpStatus(
                StatusCode::SERVICE_UNAVAILABLE
            ))),
            ErrorKind::Http(503)
        );
        let timed_out = io::Error::from(io::ErrorKind::TimedOut);
        assert_eq!(kind(timed_out.into()), ErrorKind::Timeout);
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert_eq!(
            kind(anyhow::Error::from(refused).context("could not connect")),
            ErrorKind::Connect
        );
        for io_error in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionAborted,
        ] {
            assert_eq!(kind(io::Error::from(io_error).into()), ErrorKind::Io);
        }
        for io_error in [
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
            io::ErrorKind::AddrNotAvailable,
        ] {
            assert_eq!(kind(io::Error::from(io_error).into()), ErrorKind::Connect);
        }
        assert_eq!(kind(anyhow::anyhow!("something else")), ErrorKind::Other);
        assert_eq!(ErrorKind::Http(503).to_string(), "http(503)");
    }

    mod tasks {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn submission(name: &str) -> Submission {
            Submission {
                request_time: DateTime::UNIX_EPOCH,
                folder: "waiting".to_owned(),
                file_time: DateTime::UNIX_EPOCH,
                file_bytes: 1,
                pkg_name: name.to_owned(),
                pkg_version: "1.0".to_owned(),
            }
        }

        /// A `Pretest` whose fetches count themselves, wait for `gate` and then return
        /// `outcome` (or panic, for `None`).
        fn fake(
            gate: &Arc<Semaphore>,
            outcome: Option<Outcome>,
        ) -> (Arc<Pretest>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let fake: FakeFetch = Arc::new({
                let (gate, calls) = (Arc::clone(gate), Arc::clone(&calls));
                move |_| {
                    let (gate, calls, outcome) =
                        (Arc::clone(&gate), Arc::clone(&calls), outcome.clone());
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.unwrap().forget();
                        Lookup {
                            mtime_offset_s: Some(7),
                            ..Lookup::new(outcome.expect("fake fetch panics"))
                        }
                    })
                }
            });
            let mut pretest = Arc::into_inner(Pretest::new(reqwest::Client::new())).unwrap();
            pretest.fake_fetch = Some(fake);
            (Arc::new(pretest), calls)
        }

        async fn until(condition: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !condition() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("condition not reached");
        }

        fn found() -> Outcome {
            hit()
        }

        #[tokio::test]
        async fn concurrent_lookups_share_one_task() {
            let gate = Arc::new(Semaphore::new(0));
            let (pretest, calls) = fake(&gate, Some(found()));
            let sub = submission("a");
            let first = tokio::spawn({
                let (pretest, sub) = (Arc::clone(&pretest), sub.clone());
                async move { pretest.lookup(&sub).await }
            });
            until(|| calls.load(Ordering::SeqCst) == 1).await;
            // Poll the second request once, so it joins the running lookup before the gate opens.
            let mut second = Box::pin(pretest.lookup(&sub));
            let polled = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(second.as_mut().poll(cx).is_pending())
            });
            assert!(polled.await);
            gate.add_permits(10);
            let (first, second) = (first.await.unwrap(), second.await);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!((first.outcome, second.outcome), (found(), found()));
            assert!(!first.shared && second.shared);
            assert_eq!(
                (first.mtime_offset_s, second.mtime_offset_s),
                (Some(7), None)
            );
            // Now it is cached.
            let third = pretest.lookup(&sub).await;
            assert!(third.cached);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn dropped_waiter_still_fills_the_cache() {
            let gate = Arc::new(Semaphore::new(0));
            let (pretest, calls) = fake(&gate, Some(found()));
            let sub = submission("a");
            let waited = tokio::time::timeout(Duration::from_millis(20), pretest.lookup(&sub));
            assert!(waited.await.is_err());
            gate.add_permits(10);
            until(|| pretest.cached(&Key::new(&sub)).is_some()).await;
            let lookup = pretest.lookup(&sub).await;
            assert!(lookup.cached);
            assert_eq!(lookup.outcome, found());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn panicking_fetch_fails_and_is_retried() {
            let gate = Arc::new(Semaphore::new(10));
            let (pretest, calls) = fake(&gate, None);
            let sub = submission("a");
            assert_eq!(pretest.lookup(&sub).await.outcome, Outcome::Failed);
            assert!(lock(&pretest.in_flight).is_empty());
            // Nothing was cached, so the next request tries again.
            assert_eq!(pretest.lookup(&sub).await.outcome, Outcome::Failed);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }

        #[tokio::test]
        async fn busy_is_cached_briefly() {
            let gate = Arc::new(Semaphore::new(10));
            let (pretest, calls) = fake(&gate, Some(Outcome::Busy));
            let sub = submission("a");
            assert_eq!(pretest.lookup(&sub).await.outcome, Outcome::Busy);
            let again = pretest.lookup(&sub).await;
            assert!(again.cached);
            assert_eq!(again.outcome, Outcome::Busy);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            // After BUSY_TTL, it is looked up again.
            lock(&pretest.cache).get_mut(&Key::new(&sub)).unwrap().at -= BUSY_TTL;
            assert!(!pretest.lookup(&sub).await.cached);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }

        #[tokio::test]
        async fn lookup_tasks_are_capped() {
            let gate = Arc::new(Semaphore::new(0));
            let (pretest, calls) = fake(&gate, Some(found()));
            let waiters: Vec<_> = (0..MAX_LOOKUP_TASKS)
                .map(|i| {
                    let pretest = Arc::clone(&pretest);
                    tokio::spawn(async move { pretest.lookup(&submission(&format!("p{i}"))).await })
                })
                .collect();
            until(|| calls.load(Ordering::SeqCst) == MAX_LOOKUP_TASKS).await;
            let over = pretest.lookup(&submission("over")).await;
            assert_eq!(over.outcome, Outcome::Busy);
            assert!(!over.cached);
            assert_eq!(calls.load(Ordering::SeqCst), MAX_LOOKUP_TASKS);
            // The Busy answer is cached for that key.
            assert!(pretest.lookup(&submission("over")).await.cached);
            gate.add_permits(100);
            for waiter in waiters {
                assert_eq!(waiter.await.unwrap().outcome, found());
            }
        }
    }
}
