//! Enrichment data from CRAN's package repository: which packages are currently published
//! (`src/contrib/PACKAGES`), which were archived (`src/contrib/Archive/`), and the latest
//! publication.
//!
//! Like the snapshot, this is refreshed lazily: a `/snap` request starts a refresh when the
//! data is older than the TTL (about an hour). PACKAGES is fetched with a conditional GET, and
//! the Archive listing is only fetched again when PACKAGES changed: a package only moves into
//! or out of "archived but not current" when PACKAGES changes too.

use crate::ftp::{self, Abort};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use flate2::write::GzDecoder;
use reqwest::{StatusCode, header};
use serde::Serialize;
use std::{
    collections::HashSet,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const PACKAGES_URL: &str = "https://cran.r-project.org/src/contrib/PACKAGES.gz";
const ARCHIVE_PATH: &str = "/pub/R/src/contrib/Archive/";
/// Upper bound for the compressed PACKAGES download (it is about 2 MB).
const MAX_PACKAGES_GZ_BYTES: u64 = 32 << 20;
/// Overall timeout for fetching PACKAGES.gz.
const PACKAGES_TIMEOUT: Duration = Duration::from_secs(60);
/// Deadline for the Archive `NLST` session.
const ARCHIVE_DEADLINE: Duration = Duration::from_secs(60);
/// The only fields read from PACKAGES are short, so longer lines are truncated.
const MAX_LINE_BYTES: usize = 256;

/// How a submission relates to the packages on CRAN.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Not on CRAN, and never was.
    New,
    /// Currently on CRAN.
    Update,
    /// Not currently on CRAN, but archived.
    Unarchival,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Publication {
    pub time: DateTime<Utc>,
    pub pkg_name: String,
    pub pkg_version: String,
}

/// The classification data.
#[derive(Debug, Default)]
pub struct Enrichment {
    current: HashSet<Box<str>>,
    /// Archived packages that are not current.
    archived_only: HashSet<Box<str>>,
    latest_publication: Option<Publication>,
}

impl Enrichment {
    fn new(packages: PackagesIndex, archive: impl IntoIterator<Item = String>) -> Self {
        let mut archived_only: HashSet<Box<str>> = archive
            .into_iter()
            .filter(|name| !packages.names.contains(name.as_str()))
            .map(String::into_boxed_str)
            .collect();
        archived_only.shrink_to_fit();
        Enrichment {
            current: packages.names,
            archived_only,
            latest_publication: packages.latest_publication,
        }
    }

    pub fn kind(&self, pkg_name: &str) -> Kind {
        if self.current.contains(pkg_name) {
            Kind::Update
        } else if self.archived_only.contains(pkg_name) {
            Kind::Unarchival
        } else {
            Kind::New
        }
    }

    pub fn latest_publication(&self) -> Option<&Publication> {
        self.latest_publication.as_ref()
    }
}

/// What PACKAGES provides: the set of package names and the latest publication.
#[derive(Debug, Default)]
pub struct PackagesIndex {
    names: HashSet<Box<str>>,
    latest_publication: Option<Publication>,
}

/// A streaming parser for the Debian-control-like PACKAGES format: write the (decompressed)
/// bytes in, then call `finish`. Only `Package`, `Version` and `Published` are kept.
#[derive(Default)]
pub struct PackagesParser {
    line: Vec<u8>,
    /// The current line was longer than `MAX_LINE_BYTES`; the rest of it is dropped.
    truncated: bool,
    stanza: Stanza,
    index: PackagesIndex,
}

#[derive(Default)]
struct Stanza {
    package: Option<String>,
    version: Option<String>,
    published: Option<DateTime<Utc>>,
}

impl PackagesParser {
    pub fn finish(mut self) -> PackagesIndex {
        self.end_line();
        self.end_stanza();
        self.index.names.shrink_to_fit();
        self.index
    }

    fn end_line(&mut self) {
        let mut line = std::mem::take(&mut self.line);
        self.parse_line(
            line.strip_suffix(
                b"
",
            )
            .unwrap_or(&line),
        );
        line.clear();
        self.line = line;
        self.truncated = false;
    }

    fn parse_line(&mut self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            self.end_stanza();
            return;
        }
        // Continuation lines start with whitespace; the fields read here have none.
        if line[0].is_ascii_whitespace() {
            return;
        }
        let Some((field, value)) = std::str::from_utf8(line)
            .ok()
            .and_then(|line| line.split_once(':'))
        else {
            return;
        };
        let value = value.trim();
        match field {
            "Package" => self.stanza.package = Some(value.to_owned()),
            "Version" => self.stanza.version = Some(value.to_owned()),
            "Published" => self.stanza.published = parse_published(value),
            _ => {}
        }
    }

    fn end_stanza(&mut self) {
        let Stanza {
            package,
            version,
            published,
        } = std::mem::take(&mut self.stanza);
        let Some(package) = package else { return };
        if let (Some(time), Some(version)) = (published, version)
            && self
                .index
                .latest_publication
                .as_ref()
                .is_none_or(|latest| time > latest.time)
        {
            self.index.latest_publication = Some(Publication {
                time,
                pkg_name: package.clone(),
                pkg_version: version,
            });
        }
        self.index.names.insert(package.into_boxed_str());
    }
}

impl Write for PackagesParser {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for piece in buf.split_inclusive(|&b| b == b'\n') {
            let (content, complete) = match piece.strip_suffix(b"\n") {
                Some(content) => (content, true),
                None => (piece, false),
            };
            if !self.truncated {
                let room = MAX_LINE_BYTES.saturating_sub(self.line.len());
                self.line
                    .extend_from_slice(&content[..content.len().min(room)]);
                self.truncated = content.len() > room;
            }
            if complete {
                self.end_line();
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Parses `2026-11-28 04:30:02 UTC`; some older entries lack the ` UTC`.
fn parse_published(value: &str) -> Option<DateTime<Utc>> {
    let value = value.strip_suffix("UTC").unwrap_or(value).trim_end();
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| t.and_utc())
}

enum PackagesFetch {
    NotModified,
    Modified {
        index: PackagesIndex,
        etag: Option<String>,
        /// Compressed bytes received.
        bytes: u64,
    },
}

/// Downloads PACKAGES.gz, decompressing and parsing it chunk by chunk.
async fn fetch_packages(client: &reqwest::Client, etag: Option<&str>) -> Result<PackagesFetch> {
    let mut request = client.get(PACKAGES_URL).timeout(PACKAGES_TIMEOUT);
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    let mut response = request.send().await.context("GET PACKAGES.gz failed")?;
    if response.status() == StatusCode::NOT_MODIFIED {
        return Ok(PackagesFetch::NotModified);
    }
    let response_status = response.status();
    if !response_status.is_success() {
        bail!("GET PACKAGES.gz returned {response_status}");
    }
    let etag = response
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    let mut decoder = GzDecoder::new(PackagesParser::default());
    let mut bytes = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .context("reading PACKAGES.gz failed")?
    {
        bytes += chunk.len() as u64;
        if bytes > MAX_PACKAGES_GZ_BYTES {
            bail!("PACKAGES.gz is larger than {MAX_PACKAGES_GZ_BYTES} bytes");
        }
        decoder
            .write_all(&chunk)
            .context("decompressing PACKAGES.gz failed")?;
    }
    let parser = decoder
        .finish()
        .context("decompressing PACKAGES.gz failed")?;
    let index = parser.finish();
    if index.names.is_empty() {
        bail!("PACKAGES.gz lists no packages");
    }
    Ok(PackagesFetch::Modified { index, etag, bytes })
}

async fn fetch_archive(abort: Abort) -> Result<Vec<String>> {
    let names = ftp::nlst(ARCHIVE_PATH.to_owned(), abort, ARCHIVE_DEADLINE).await?;
    if names.is_empty() {
        bail!("NLST {ARCHIVE_PATH} returned no names");
    }
    Ok(names)
}

pub struct Config {
    /// How long enrichment data counts as fresh.
    pub ttl: Duration,
    /// How long to wait after a failed refresh before trying again.
    pub retry_backoff: Duration,
}

/// A lazily refreshed cache of the `Enrichment`. Requests never wait for it, except a cold
/// start, which may wait briefly (see `wait`).
pub struct EnrichmentCache {
    config: Config,
    client: reqwest::Client,
    state: watch::Sender<State>,
}

#[derive(Default)]
struct State {
    data: Option<Arc<Enrichment>>,
    /// The ETag of the PACKAGES.gz that `data` was built from.
    etag: Option<String>,
    checked_at: Option<Instant>,
    failed_at: Option<Instant>,
    /// The in-flight refresh, if any; its Archive `NLST` can be aborted.
    refresh: Option<Abort>,
}

impl State {
    fn should_refresh(&self, config: &Config, now: Instant) -> bool {
        let stale = self
            .checked_at
            .is_none_or(|t| now.duration_since(t) >= config.ttl);
        let backing_off = self
            .failed_at
            .is_some_and(|t| now.duration_since(t) < config.retry_backoff);
        self.refresh.is_none() && stale && !backing_off
    }
}

impl EnrichmentCache {
    pub fn new(config: Config, client: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            config,
            client,
            state: watch::Sender::new(State::default()),
        })
    }

    /// The current enrichment data, if any.
    pub fn current(&self) -> Option<Arc<Enrichment>> {
        self.state.borrow().data.clone()
    }

    /// Waits at most `timeout` for enrichment data, if a refresh is in flight and nothing has
    /// been fetched yet.
    pub async fn wait(&self, timeout: Duration) -> Option<Arc<Enrichment>> {
        let mut rx = self.state.subscribe();
        let ready = rx.wait_for(|s| s.data.is_some() || s.refresh.is_none());
        let _ = tokio::time::timeout(timeout, ready).await;
        self.current()
    }

    /// Aborts the in-flight refresh's FTP session, if any (used on shutdown).
    pub fn abort_refresh(&self) {
        if let Some(abort) = &self.state.borrow().refresh {
            abort.abort();
        }
    }

    /// Starts a background refresh if the data is stale.
    pub fn refresh_if_stale(self: &Arc<Self>) {
        let now = Instant::now();
        let mut started = None;
        self.state.send_if_modified(|s| {
            if !s.should_refresh(&self.config, now) {
                return false;
            }
            let abort = Abort::default();
            s.refresh = Some(abort.clone());
            started = Some((abort, s.data.is_some().then(|| s.etag.clone()).flatten()));
            true
        });
        if let Some((abort, etag)) = started {
            tokio::spawn(Arc::clone(self).refresh(abort, etag));
        }
    }

    async fn refresh(self: Arc<Self>, abort: Abort, etag: Option<String>) {
        // Releases the refresh slot even if this task panics or is cancelled.
        let mut guard = RefreshGuard {
            state: &self.state,
            finished: false,
        };
        let started = Instant::now();
        let result = self.fetch(abort, etag).await;
        let now = Instant::now();
        let duration_ms = now.duration_since(started).as_millis();

        match &result {
            Ok(Refreshed::NotModified) => {
                tracing::info!(duration_ms, packages_status = 304, "Enrichment refreshed");
            }
            Ok(Refreshed::Modified {
                data,
                packages_bytes,
                ..
            }) => tracing::info!(
                duration_ms,
                packages_status = 200,
                packages_bytes,
                current = data.current.len(),
                archived_only = data.archived_only.len(),
                latest_publication = ?data.latest_publication.as_ref().map(|p| p.time),
                "Enrichment refreshed"
            ),
            Err(err) => {
                tracing::error!(
                    duration_ms,
                    error = format!("{err:#}"),
                    "Enrichment refresh failed"
                );
            }
        }

        self.state.send_modify(|s| {
            s.refresh = None;
            match result {
                Ok(refreshed) => {
                    if let Refreshed::Modified { data, etag, .. } = refreshed {
                        s.data = Some(Arc::new(data));
                        s.etag = etag;
                    }
                    s.checked_at = Some(now);
                    s.failed_at = None;
                }
                Err(_) => s.failed_at = Some(now),
            }
        });
        guard.finished = true;
    }

    /// With an ETag (i.e. existing data), PACKAGES is checked first and the Archive listing
    /// is only fetched if it changed. Without one, both are fetched concurrently. Either
    /// both succeed or the refresh fails, so the data stays consistent.
    async fn fetch(&self, abort: Abort, etag: Option<String>) -> Result<Refreshed> {
        let (packages, archive) = match etag {
            Some(etag) => match fetch_packages(&self.client, Some(&etag)).await? {
                PackagesFetch::NotModified => return Ok(Refreshed::NotModified),
                modified => (modified, fetch_archive(abort).await?),
            },
            None => tokio::try_join!(fetch_packages(&self.client, None), fetch_archive(abort))?,
        };
        let PackagesFetch::Modified { index, etag, bytes } = packages else {
            bail!("unexpected 304 for an unconditional GET of PACKAGES.gz");
        };
        Ok(Refreshed::Modified {
            data: Enrichment::new(index, archive),
            etag,
            packages_bytes: bytes,
        })
    }
}

enum Refreshed {
    NotModified,
    Modified {
        data: Enrichment,
        etag: Option<String>,
        packages_bytes: u64,
    },
}

/// Clears the refresh slot if `EnrichmentCache::refresh` ends without finishing (panic or
/// cancellation), counting that as a failure.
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
    use chrono::TimeZone;

    /// Real stanzas from CRAN's PACKAGES (2026-11-28), including the latest publication
    /// (pulso), a recommended package listed twice (MASS, once with `Path:`) and an old
    /// `Published` without ` UTC` (ABC.RAP).
    const PACKAGES: &str = include_str!("../tests/fixtures/PACKAGES");

    fn parse_packages(content: &[u8]) -> PackagesIndex {
        let mut parser = PackagesParser::default();
        parser.write_all(content).unwrap();
        parser.finish()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        Utc.from_utc_datetime(&NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap())
    }

    #[test]
    fn parses_names_and_latest_publication() {
        let index = parse_packages(PACKAGES.as_bytes());
        let mut names: Vec<_> = index.names.iter().map(AsRef::as_ref).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "ABC.RAP",
                "AalenJohansen",
                "MASS",
                "a11yShiny",
                "a5R",
                "pulso",
                "zoo"
            ]
        );
        assert_eq!(
            index.latest_publication,
            Some(Publication {
                time: utc("2026-11-28 04:30:02"),
                pkg_name: "pulso".to_owned(),
                pkg_version: "0.2.1".to_owned(),
            })
        );
    }

    #[test]
    fn parsing_is_independent_of_chunking() {
        let whole = parse_packages(PACKAGES.as_bytes());
        for chunk_size in [1, 2, 7, 64, 4096] {
            let mut parser = PackagesParser::default();
            for chunk in PACKAGES.as_bytes().chunks(chunk_size) {
                parser.write_all(chunk).unwrap();
            }
            let index = parser.finish();
            assert_eq!(index.names, whole.names, "chunk size {chunk_size}");
            assert_eq!(index.latest_publication, whole.latest_publication);
        }
    }

    #[test]
    fn parses_gzipped_packages() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(PACKAGES.as_bytes()).unwrap();
        let compressed = gz.finish().unwrap();
        let mut decoder = GzDecoder::new(PackagesParser::default());
        for chunk in compressed.chunks(100) {
            decoder.write_all(chunk).unwrap();
        }
        let index = decoder.finish().unwrap().finish();
        assert_eq!(index.names.len(), 7);
        assert_eq!(index.latest_publication.unwrap().pkg_name, "pulso");
    }

    #[test]
    fn handles_crlf_and_missing_final_newline() {
        let content = concat!(
            "Package: a
Version: 1
Published: 2026-01-01 00:00:00 UTC

",
            "Package: b
Version: 2
Published: 2026-01-02 00:00:00 UTC",
        );
        let index = parse_packages(content.as_bytes());
        assert_eq!(index.names.len(), 2);
        let latest = index.latest_publication.unwrap();
        assert_eq!(
            (latest.pkg_name.as_str(), latest.pkg_version.as_str()),
            ("b", "2")
        );
    }

    #[test]
    fn overlong_lines_are_truncated() {
        let long = "x".repeat(10 * MAX_LINE_BYTES);
        let content = format!("Package: abc\nDescription: {long}\nVersion: 1.0\n\n");
        let index = parse_packages(content.as_bytes());
        assert!(index.names.contains("abc"));
    }

    #[test]
    fn parses_published_with_and_without_utc() {
        assert_eq!(
            parse_published("2026-11-28 04:30:02 UTC"),
            Some(utc("2026-11-28 04:30:02"))
        );
        assert_eq!(
            parse_published("2016-10-20 10:52:16"),
            Some(utc("2016-10-20 10:52:16"))
        );
        assert_eq!(parse_published("yesterday"), None);
    }

    #[test]
    fn classifies_submissions() {
        let index = parse_packages(PACKAGES.as_bytes());
        // Archive dirs from CRAN's NLST (2026-11-28): current packages appear there too.
        let archive = ["A3", "AalenJohansen", "MASS", "dlm.ext", "plyr2"].map(str::to_owned);
        let enrichment = Enrichment::new(index, archive);
        assert_eq!(enrichment.kind("zoo"), Kind::Update);
        assert_eq!(enrichment.kind("AalenJohansen"), Kind::Update);
        assert_eq!(enrichment.kind("A3"), Kind::Unarchival);
        assert_eq!(enrichment.kind("dlm.ext"), Kind::Unarchival);
        assert_eq!(enrichment.kind("brandnew"), Kind::New);
        // Names are case-sensitive, as on CRAN.
        assert_eq!(enrichment.kind("Zoo"), Kind::New);
        // Only archived-but-not-current names are stored.
        assert_eq!(enrichment.archived_only.len(), 3);
    }

    #[test]
    fn kind_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&[Kind::New, Kind::Update, Kind::Unarchival]).unwrap(),
            r#"["new","update","unarchival"]"#
        );
    }

    #[test]
    fn refreshes_hourly_and_backs_off_after_failures() {
        let config = Config {
            ttl: Duration::from_hours(1),
            retry_backoff: Duration::from_mins(5),
        };
        let now = Instant::now() + Duration::from_hours(2);
        let ago = |secs| Some(now.checked_sub(Duration::from_secs(secs)).unwrap());
        let state = |checked_at, failed_at| State {
            checked_at,
            failed_at,
            ..State::default()
        };
        assert!(state(None, None).should_refresh(&config, now));
        assert!(!state(ago(30 * 60), None).should_refresh(&config, now));
        assert!(state(ago(60 * 60), None).should_refresh(&config, now));
        assert!(!state(None, ago(60)).should_refresh(&config, now));
        assert!(state(None, ago(6 * 60)).should_refresh(&config, now));
        let running = State {
            refresh: Some(Abort::default()),
            ..State::default()
        };
        assert!(!running.should_refresh(&config, now));
    }
}
