//! Enrichment data from CRAN's package repository: which packages are currently published
//! (`src/contrib/PACKAGES`), which were archived (`src/contrib/Archive/`), and the latest
//! publication.
//!
//! Like the snapshot, this is refreshed lazily: a `/snap` request starts a refresh when the
//! data is older than the TTL (about an hour). PACKAGES is fetched with a conditional GET, and
//! the Archive listing is only fetched again when PACKAGES changed: a package only moves into
//! or out of "archived but not current" when PACKAGES changes too.

use crate::{cache::Abort, snapshot::percent_decode};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use flate2::write::GzDecoder;
use reqwest::{RequestBuilder, Response, StatusCode, header};
use serde::Serialize;
use std::{
    collections::HashSet,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const PACKAGES_URL: &str = "https://cran.r-project.org/src/contrib/PACKAGES.gz";
const ARCHIVE_URL: &str = "https://cran.r-project.org/src/contrib/Archive/";
/// Upper bound for the compressed PACKAGES download (it is about 2 MB).
const MAX_PACKAGES_GZ_BYTES: u64 = 32 << 20;
/// Overall timeout for fetching PACKAGES.gz.
const PACKAGES_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for the Archive listing as received (about 300 KB gzipped, 6 MB plain).
const MAX_ARCHIVE_BYTES: u64 = 64 << 20;
/// Overall timeout for fetching the Archive listing.
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(60);
/// Archive listing rows are about 200 bytes; the link comes early, so the rest of longer
/// lines is dropped.
const MAX_ARCHIVE_LINE_BYTES: usize = 1024;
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

type Names = HashSet<Box<str>>;

/// The classification data.
#[derive(Debug, Default)]
pub struct Enrichment {
    current: Names,
    /// All packages with an Archive folder, current ones included. Kept as is (and shared
    /// with the next refresh) while the Archive listing is unchanged.
    archived: Arc<Names>,
    latest_publication: Option<Publication>,
}

impl Enrichment {
    fn new(packages: PackagesIndex, archived: Arc<Names>) -> Self {
        Enrichment {
            current: packages.names,
            archived,
            latest_publication: packages.latest_publication,
        }
    }

    /// The number of archived packages that are not current.
    fn archived_only(&self) -> usize {
        self.archived
            .iter()
            .filter(|name| !self.current.contains(*name))
            .count()
    }

    pub fn kind(&self, pkg_name: &str) -> Kind {
        if self.current.contains(pkg_name) {
            Kind::Update
        } else if self.archived.contains(pkg_name) {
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
    names: Names,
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
        self.parse_line(line.strip_suffix(b"\r").unwrap_or(&line));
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

/// The validators of a fetched resource, for conditional GETs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Validators {
    etag: Option<String>,
    last_modified: Option<String>,
}

impl Validators {
    fn of(response: &Response) -> Self {
        let get = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        Validators {
            etag: get(header::ETAG),
            last_modified: get(header::LAST_MODIFIED),
        }
    }

    fn apply(&self, mut request: RequestBuilder) -> RequestBuilder {
        if let Some(etag) = &self.etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &self.last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, last_modified);
        }
        request
    }
}

/// The result of a conditional GET.
enum Fetched<T> {
    NotModified,
    Modified {
        data: T,
        validators: Validators,
        /// Bytes received.
        bytes: u64,
    },
}

/// Sends `request`; `Ok(None)` on 304, otherwise the successful response.
async fn send(request: RequestBuilder, what: &str) -> Result<Option<Response>> {
    let response = request
        .send()
        .await
        .with_context(|| format!("GET {what} failed"))?;
    let status = response.status();
    if status == StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if !status.is_success() {
        bail!("GET {what} returned {status}");
    }
    Ok(Some(response))
}

/// Streams the body of `response` into `sink`, failing beyond `max_bytes`. Returns the sink
/// and the number of bytes received.
async fn stream_body<W: Write>(
    mut response: Response,
    mut sink: W,
    max_bytes: u64,
    what: &str,
) -> Result<(W, u64)> {
    let mut bytes = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("reading {what} failed"))?
    {
        bytes += chunk.len() as u64;
        if bytes > max_bytes {
            bail!("{what} is larger than {max_bytes} bytes");
        }
        sink.write_all(&chunk)
            .with_context(|| format!("decompressing {what} failed"))?;
    }
    Ok((sink, bytes))
}

/// Downloads PACKAGES.gz, decompressing and parsing it chunk by chunk.
async fn fetch_packages(
    client: &reqwest::Client,
    validators: &Validators,
) -> Result<Fetched<PackagesIndex>> {
    let request = validators.apply(client.get(PACKAGES_URL).timeout(PACKAGES_TIMEOUT));
    let Some(response) = send(request, "PACKAGES.gz").await? else {
        return Ok(Fetched::NotModified);
    };
    let validators = Validators::of(&response);
    let decoder = GzDecoder::new(PackagesParser::default());
    let (decoder, bytes) =
        stream_body(response, decoder, MAX_PACKAGES_GZ_BYTES, "PACKAGES.gz").await?;
    let parser = decoder
        .finish()
        .context("decompressing PACKAGES.gz failed")?;
    let index = parser.finish();
    if index.names.is_empty() {
        bail!("PACKAGES.gz lists no packages");
    }
    Ok(Fetched::Modified {
        data: index,
        validators,
        bytes,
    })
}

/// Downloads the HTML listing of `src/contrib/Archive/` (gzip-compressed if the server
/// agrees), keeping only the folder names.
async fn fetch_archive(
    client: &reqwest::Client,
    validators: &Validators,
) -> Result<Fetched<Names>> {
    let request = validators.apply(
        client
            .get(ARCHIVE_URL)
            .timeout(ARCHIVE_TIMEOUT)
            .header(header::ACCEPT_ENCODING, "gzip"),
    );
    let Some(response) = send(request, "Archive/").await? else {
        return Ok(Fetched::NotModified);
    };
    let validators = Validators::of(&response);
    let gzipped = response
        .headers()
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let (parser, bytes) = if gzipped {
        let decoder = GzDecoder::new(ArchiveParser::default());
        let (decoder, bytes) =
            stream_body(response, decoder, MAX_ARCHIVE_BYTES, "Archive/").await?;
        let parser = decoder.finish().context("decompressing Archive/ failed")?;
        (parser, bytes)
    } else {
        stream_body(
            response,
            ArchiveParser::default(),
            MAX_ARCHIVE_BYTES,
            "Archive/",
        )
        .await?
    };
    let names = parser.finish();
    if names.is_empty() {
        bail!("the Archive/ listing has no folders");
    }
    Ok(Fetched::Modified {
        data: names,
        validators,
        bytes,
    })
}

/// A streaming parser for an Apache directory listing that collects the folder names (rows
/// linking to `name/`).
#[derive(Default)]
struct ArchiveParser {
    line: Vec<u8>,
    truncated: bool,
    names: Names,
}

impl ArchiveParser {
    fn finish(mut self) -> Names {
        self.end_line();
        self.names.shrink_to_fit();
        self.names
    }

    fn end_line(&mut self) {
        if let Some(name) = std::str::from_utf8(&self.line)
            .ok()
            .and_then(archive_folder)
        {
            self.names.insert(name.into_boxed_str());
        }
        self.line.clear();
        self.truncated = false;
    }
}

/// The folder a listing row links to, e.g. `A3` for `<tr><td ...><a href="A3/">A3/</a>...`.
fn archive_folder(line: &str) -> Option<String> {
    let line = line.trim_start();
    if !line.starts_with("<tr><td") {
        return None;
    }
    let (_, rest) = line.split_once("<a href=\"")?;
    let (href, _) = rest.split_once('"')?;
    let name = href.strip_suffix('/')?;
    // Skips the parent directory (an absolute link) and anything unexpected.
    if name.is_empty() || name.contains(['/', '?']) {
        return None;
    }
    percent_decode(name).ok()
}

impl Write for ArchiveParser {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for piece in buf.split_inclusive(|&b| b == b'\n') {
            let (content, complete) = match piece.strip_suffix(b"\n") {
                Some(content) => (content, true),
                None => (piece, false),
            };
            if !self.truncated {
                let room = MAX_ARCHIVE_LINE_BYTES.saturating_sub(self.line.len());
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
    /// The validators of the PACKAGES.gz and Archive listing that `data` was built from.
    packages: Validators,
    archive: Validators,
    checked_at: Option<Instant>,
    failed_at: Option<Instant>,
    /// The in-flight refresh, if any.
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

    /// Aborts the in-flight refresh, if any (used on shutdown).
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
            let previous = s.data.as_ref().map(|data| Previous {
                packages: s.packages.clone(),
                archive: s.archive.clone(),
                archived: Arc::clone(&data.archived),
            });
            started = Some((abort, previous));
            true
        });
        if let Some((abort, previous)) = started {
            abort.spawn(Arc::clone(self).refresh(previous));
        }
    }

    async fn refresh(self: Arc<Self>, previous: Option<Previous>) {
        // Releases the refresh slot even if this task panics or is cancelled.
        let mut guard = RefreshGuard {
            state: &self.state,
            finished: false,
        };
        let started = Instant::now();
        let result = self.fetch(previous).await;
        let now = Instant::now();
        let duration_ms = now.duration_since(started).as_millis();

        match &result {
            Ok(Refreshed::NotModified) => {
                tracing::info!(duration_ms, packages_status = 304, "Enrichment refreshed");
            }
            Ok(Refreshed::Modified {
                data,
                packages_bytes,
                archive_status,
                archive_bytes,
                ..
            }) => tracing::info!(
                duration_ms,
                packages_status = 200,
                packages_bytes,
                archive_status,
                archive_bytes,
                current = data.current.len(),
                archived_only = data.archived_only(),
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
                    if let Refreshed::Modified {
                        data,
                        packages,
                        archive,
                        ..
                    } = refreshed
                    {
                        s.data = Some(Arc::from(data));
                        s.packages = packages;
                        s.archive = archive;
                    }
                    s.checked_at = Some(now);
                    s.failed_at = None;
                }
                Err(_) => s.failed_at = Some(now),
            }
        });
        guard.finished = true;
    }

    /// With existing data, PACKAGES is checked first (conditional GET) and the Archive listing
    /// is only fetched if it changed, again conditionally. Without data, both are fetched
    /// concurrently. Either both succeed or the refresh fails, so the data stays consistent.
    async fn fetch(&self, previous: Option<Previous>) -> Result<Refreshed> {
        let client = &self.client;
        let (packages, archive, previous_archive) = match previous {
            Some(previous) => match fetch_packages(client, &previous.packages).await? {
                Fetched::NotModified => return Ok(Refreshed::NotModified),
                modified => (
                    modified,
                    fetch_archive(client, &previous.archive).await?,
                    Some((previous.archived, previous.archive)),
                ),
            },
            None => {
                let none = Validators::default();
                let (packages, archive) =
                    tokio::try_join!(fetch_packages(client, &none), fetch_archive(client, &none))?;
                (packages, archive, None)
            }
        };
        let Fetched::Modified {
            data: index,
            validators: packages,
            bytes: packages_bytes,
        } = packages
        else {
            bail!("unexpected 304 for PACKAGES.gz");
        };
        let (archived, archive, archive_status, archive_bytes) = match (archive, previous_archive) {
            (
                Fetched::Modified {
                    data,
                    validators,
                    bytes,
                },
                _,
            ) => (Arc::new(data), validators, 200, bytes),
            (Fetched::NotModified, Some((archived, validators))) => (archived, validators, 304, 0),
            (Fetched::NotModified, None) => bail!("unexpected 304 for Archive/"),
        };
        Ok(Refreshed::Modified {
            data: Box::new(Enrichment::new(index, archived)),
            packages,
            archive,
            packages_bytes,
            archive_status,
            archive_bytes,
        })
    }
}

/// What a refresh with existing data needs from it.
struct Previous {
    packages: Validators,
    archive: Validators,
    archived: Arc<Names>,
}

enum Refreshed {
    NotModified,
    Modified {
        data: Box<Enrichment>,
        packages: Validators,
        archive: Validators,
        packages_bytes: u64,
        archive_status: u16,
        archive_bytes: u64,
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
            "Package: a\r\nVersion: 1\r\nPublished: 2026-01-01 00:00:00 UTC\r\n\r\n",
            "Package: b\r\nVersion: 2\r\nPublished: 2026-01-02 00:00:00 UTC",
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
        // Archive folders on CRAN (2026-11-28): current packages appear there too.
        let archive = ["A3", "AalenJohansen", "MASS", "dlm.ext", "plyr2"];
        let enrichment = Enrichment::new(index, Arc::new(archive.map(Box::from).into()));
        assert_eq!(enrichment.kind("zoo"), Kind::Update);
        assert_eq!(enrichment.kind("AalenJohansen"), Kind::Update);
        assert_eq!(enrichment.kind("A3"), Kind::Unarchival);
        assert_eq!(enrichment.kind("dlm.ext"), Kind::Unarchival);
        assert_eq!(enrichment.kind("brandnew"), Kind::New);
        // Names are case-sensitive, as on CRAN.
        assert_eq!(enrichment.kind("Zoo"), Kind::New);
        assert_eq!(enrichment.archived_only(), 3);
    }

    /// Rows from CRAN's `src/contrib/Archive/` listing (2026-12-22).
    const ARCHIVE: &str = concat!(
        "<html><head><title>Index of /src/contrib/Archive</title></head><body>\n",
        "<table>\n",
        "   <tr><th valign=\"top\"><img src=\"/icons/blank.gif\" alt=\"[ICO]\"></th><th><a href=\"?C=N;O=D\">Name</a></th></tr>\n",
        "<tr><td valign=\"top\"><img src=\"/icons/back.gif\" alt=\"[PARENTDIR]\"></td><td><a href=\"/src/contrib/\">Parent Directory</a></td><td>&nbsp;</td><td align=\"right\">  - </td><td>&nbsp;</td></tr>\n",
        "<tr><td valign=\"top\"><img src=\"/icons/folder.gif\" alt=\"[DIR]\"></td><td><a href=\"A3/\">A3/</a></td><td align=\"right\">2015-08-16 23:05  </td><td align=\"right\">  - </td><td>&nbsp;</td></tr>\n",
        "<tr><td valign=\"top\"><img src=\"/icons/folder.gif\" alt=\"[DIR]\"></td><td><a href=\"dlm.ext/\">dlm.ext/</a></td><td align=\"right\">2024-01-09 10:01  </td><td align=\"right\">  - </td><td>&nbsp;</td></tr>\n",
        "<tr><td valign=\"top\"><img src=\"/icons/folder.gif\" alt=\"[DIR]\"></td><td><a href=\"a%2Bb/\">a+b/</a></td><td align=\"right\">2024-01-09 10:01  </td><td align=\"right\">  - </td><td>&nbsp;</td></tr>\n",
        "<tr><td valign=\"top\"><img src=\"/icons/unknown.gif\" alt=\"[   ]\"></td><td><a href=\"README\">README</a></td><td align=\"right\">2024-01-09 10:01  </td><td align=\"right\">1.2K</td><td>&nbsp;</td></tr>\n",
        "   <tr><th colspan=\"5\"><hr></th></tr>\n",
        "</table></body></html>\n",
    );

    #[test]
    fn parses_archive_listing_in_any_chunks() {
        for chunk_size in [1, 3, 64, 4096] {
            let mut parser = ArchiveParser::default();
            for chunk in ARCHIVE.as_bytes().chunks(chunk_size) {
                parser.write_all(chunk).unwrap();
            }
            let mut names: Vec<_> = parser.finish().into_iter().collect();
            names.sort_unstable();
            assert_eq!(names, ["A3".into(), "a+b".into(), "dlm.ext".into()]);
        }
    }

    #[test]
    fn archive_rows_must_link_to_a_folder() {
        assert_eq!(
            archive_folder(r#"<tr><td><a href="x/">x/</a>"#).as_deref(),
            Some("x")
        );
        assert_eq!(archive_folder(r#"<tr><td><a href="/">Parent</a>"#), None);
        assert_eq!(archive_folder(r#"<tr><td><a href="a/b/">a/b/</a>"#), None);
        assert_eq!(
            archive_folder(r#"<tr><th><a href="?C=N;O=D/">Name</a>"#),
            None
        );
        assert_eq!(archive_folder(r#"<a href="x/">x/</a>"#), None);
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
