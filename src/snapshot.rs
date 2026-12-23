//! Capturing a snapshot of the package submissions in CRAN's incoming folder, from its HTTPS
//! directory listings (Apache autoindex pages).

use crate::cran::{Enrichment, Publication};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, NaiveDateTime, SubsecRound, TimeDelta, Utc};
use chrono_tz::Europe::Vienna;
use regex::Regex;
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize, Serializer};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::Semaphore, task::JoinSet};

const INCOMING_URL: &str = "https://cran.r-project.org/incoming/";
/// How many folder levels below `/incoming/` are listed.
const MAX_DEPTH: usize = 2;
/// How many listings are fetched at once.
const MAX_CONCURRENT_LISTINGS: usize = 4;
/// Timeout for each listing request.
const LISTING_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for one listing page: generous, as they are a few KB to a few hundred KB (about
/// 200 bytes per row).
const MAX_LISTING_BYTES: usize = 32 << 20;
/// How long to wait before retrying a listing after a timeout or 5xx (once).
const RETRY_BACKOFF: Duration = Duration::from_secs(1);
/// Hard limit for a whole capture.
const CAPTURE_DEADLINE: Duration = Duration::from_mins(2);

fn package_file_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+)_(.+)\.tar\.gz$").unwrap())
}

/// One entry row of an Apache fancy index: link target, last modified and size cells.
fn listing_row_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^<tr><td[^>]*>.*?</td><td><a href="([^"]*)">.*?</a></td><td[^>]*>([^<]*)</td><td[^>]*>([^<]*)</td>"#,
        )
        .unwrap()
    })
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Submission {
    pub request_time: DateTime<Utc>,
    pub folder: String,
    pub file_time: DateTime<Utc>,
    pub file_bytes: usize,
    pub pkg_name: String,
    pub pkg_version: String,
}

impl Submission {
    /// The tarball's HTTPS URL.
    pub fn url(&self) -> Url {
        let mut url = folder_url(&self.folder);
        url.path_segments_mut()
            .expect("base URL has a path")
            .pop()
            .push(&format!("{}_{}.tar.gz", self.pkg_name, self.pkg_version));
        url
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    capture_time: DateTime<Utc>,
    capture_duration: i64,
    submissions: Vec<Submission>,
}

impl Snapshot {
    /// A snapshot without submissions: the placeholder until the first capture succeeds (it is
    /// never served; see `Lookup::age`).
    pub fn empty() -> Snapshot {
        Snapshot {
            capture_time: Utc::now(),
            capture_duration: 0,
            submissions: Vec::new(),
        }
    }

    pub fn submission_count(&self) -> usize {
        self.submissions.len()
    }

    /// The submission of `pkg_name` at `pkg_version`. If it is in several folders (e.g. an
    /// older copy in `archive`), the most recent file wins.
    pub fn find(&self, pkg_name: &str, pkg_version: &str) -> Option<&Submission> {
        self.submissions
            .iter()
            .filter(|s| s.pkg_name == pkg_name && s.pkg_version == pkg_version)
            .max_by_key(|s| s.file_time)
    }

    /// A serializable view of the snapshot that adds `kind` to each submission and
    /// `latest_publication`, both `null` if `enrichment` is `None`.
    pub fn enriched<'a>(&'a self, enrichment: Option<&'a Enrichment>) -> EnrichedSnapshot<'a> {
        EnrichedSnapshot {
            capture_time: self.capture_time,
            capture_duration: self.capture_duration,
            submissions: EnrichedSubmissions {
                submissions: &self.submissions,
                enrichment,
            },
            latest_publication: enrichment.and_then(Enrichment::latest_publication),
        }
    }

    /// Captures a fresh snapshot from CRAN's incoming listings: the root, then each folder
    /// down to `MAX_DEPTH`, level by level. Every request has a timeout, and the whole
    /// capture is bounded by `CAPTURE_DEADLINE`.
    pub async fn capture(client: &reqwest::Client) -> Result<Snapshot> {
        let capture_time = Utc::now();
        let request_time = capture_time.round_subsecs(0);
        // No partial results: if this fails, the cache keeps the old data and retries.
        let client = client.clone();
        let fetcher: Fetcher = Arc::new(move |folder| {
            let client = client.clone();
            Box::pin(async move { fetch_listing(&client, &folder).await })
        });
        let listing = list_incoming(fetcher, request_time, RETRY_BACKOFF);
        let submissions = tokio::time::timeout(CAPTURE_DEADLINE, listing)
            .await
            .map_err(|_| anyhow!("capture exceeded the deadline of {CAPTURE_DEADLINE:?}"))??;
        Ok(Snapshot {
            capture_time: request_time,
            capture_duration: Utc::now()
                .signed_duration_since(capture_time)
                .num_milliseconds(),
            submissions,
        })
    }
}

/// See `Snapshot::enriched`.
#[derive(Serialize)]
pub struct EnrichedSnapshot<'a> {
    capture_time: DateTime<Utc>,
    capture_duration: i64,
    submissions: EnrichedSubmissions<'a>,
    latest_publication: Option<&'a Publication>,
}

struct EnrichedSubmissions<'a> {
    submissions: &'a [Submission],
    enrichment: Option<&'a Enrichment>,
}

impl Serialize for EnrichedSubmissions<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Enriched<'a> {
            #[serde(flatten)]
            submission: &'a Submission,
            kind: Option<crate::cran::Kind>,
        }
        serializer.collect_seq(self.submissions.iter().map(|submission| Enriched {
            submission,
            kind: self.enrichment.map(|e| e.kind(&submission.pkg_name)),
        }))
    }
}

/// The listing URL of `folder` (relative to `/incoming/`, `""` for the root), with a
/// trailing slash.
fn folder_url(folder: &str) -> Url {
    let mut url = Url::parse(INCOMING_URL).expect("valid base URL");
    url.path_segments_mut()
        .expect("base URL has a path")
        .pop_if_empty()
        .extend(folder.split('/').filter(|part| !part.is_empty()))
        .push("");
    url
}

/// How fetching one listing went.
enum Fetch {
    Page(String),
    /// 404 or 403: the folder disappeared since its parent was listed, or is not readable.
    Gone,
    /// A timeout, connection error or 5xx: worth one retry.
    Retry(anyhow::Error),
    Fail(anyhow::Error),
}

/// Fetches the listing of a folder (relative to `/incoming/`); replaceable in tests.
type Fetcher = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Fetch> + Send>> + Send + Sync>;

/// Error messages and logs name no folder below the root (person folders carry names).
fn describe(folder: &str) -> &'static str {
    if folder.is_empty() {
        "the /incoming/ listing"
    } else {
        "a subfolder listing"
    }
}

async fn list_incoming(
    fetcher: Fetcher,
    request_time: DateTime<Utc>,
    retry_backoff: Duration,
) -> Result<Vec<Submission>> {
    let mut submissions = Vec::new();
    let mut rows = RowCount::default();
    let mut level = vec![String::new()];
    for depth in 0..=MAX_DEPTH {
        let mut next = Vec::new();
        let pages = fetch_listings(&fetcher, &level, retry_backoff).await?;
        for (folder, page) in level.iter().zip(pages) {
            let Some(page) = page else { continue };
            let listing = parse_listing(&page, folder, request_time)
                .with_context(|| format!("parsing {} failed", describe(folder)))?;
            if folder.is_empty() && listing.rows.entries == 0 {
                bail!("the /incoming/ listing has no entries");
            }
            rows.add(listing.rows);
            submissions.extend(listing.submissions);
            // The depth limit also bounds loops through symlinked folders.
            if depth < MAX_DEPTH {
                next.extend(listing.folders.into_iter().map(|name| join(folder, &name)));
            }
        }
        level = next;
    }
    rows.check()?;
    let (submissions, duplicates) = dedupe(submissions);
    if duplicates > 0 {
        tracing::warn!(
            duplicates,
            "Dropped duplicate submissions listed in two folders"
        );
    }
    Ok(submissions)
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

fn folder_depth(folder: &str) -> usize {
    if folder.is_empty() {
        0
    } else {
        folder.matches('/').count() + 1
    }
}

/// Drops submissions identical (name, version, size and time) to one in another folder, as a
/// symlinked folder would list them twice. The deeper folder wins (person folders are where
/// files really are); on a tie, the first one listed.
fn dedupe(submissions: Vec<Submission>) -> (Vec<Submission>, usize) {
    let mut kept: HashMap<(&str, &str, usize, DateTime<Utc>), usize> = HashMap::new();
    for (i, s) in submissions.iter().enumerate() {
        let key = (
            s.pkg_name.as_str(),
            s.pkg_version.as_str(),
            s.file_bytes,
            s.file_time,
        );
        match kept.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(i);
            }
            Entry::Occupied(mut entry) => {
                if folder_depth(&s.folder) > folder_depth(&submissions[*entry.get()].folder) {
                    entry.insert(i);
                }
            }
        }
    }
    let kept: HashSet<usize> = kept.into_values().collect();
    let duplicates = submissions.len() - kept.len();
    let submissions = submissions
        .into_iter()
        .enumerate()
        .filter_map(|(i, s)| kept.contains(&i).then_some(s))
        .collect();
    (submissions, duplicates)
}

/// Fetches the listings of `folders`, at most `MAX_CONCURRENT_LISTINGS` at once, in order.
/// `None` for a subfolder that is gone.
async fn fetch_listings(
    fetcher: &Fetcher,
    folders: &[String],
    retry_backoff: Duration,
) -> Result<Vec<Option<String>>> {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_LISTINGS));
    let mut tasks = JoinSet::new();
    for (i, folder) in folders.iter().enumerate() {
        let (fetcher, folder, permits) =
            (Arc::clone(fetcher), folder.clone(), Arc::clone(&permits));
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            (i, fetch_with_retry(&fetcher, folder, retry_backoff).await)
        });
    }
    let mut pages = vec![None; folders.len()];
    // Returning early drops `tasks`, which aborts the remaining requests.
    while let Some(joined) = tasks.join_next().await {
        let (i, page) = joined.context("listing task panicked")?;
        pages[i] = page?;
    }
    Ok(pages)
}

/// Fetches one listing, retrying once after `retry_backoff` on timeouts and 5xx. A gone
/// subfolder is skipped (`None`); the root must be there.
async fn fetch_with_retry(
    fetcher: &Fetcher,
    folder: String,
    retry_backoff: Duration,
) -> Result<Option<String>> {
    let mut retried = false;
    loop {
        match fetcher(folder.clone()).await {
            Fetch::Page(page) => return Ok(Some(page)),
            Fetch::Gone if !folder.is_empty() => {
                tracing::warn!("Skipping a subfolder that is gone or forbidden");
                tracing::debug!(folder, "Skipped folder");
                return Ok(None);
            }
            Fetch::Gone => bail!("the /incoming/ listing is gone or forbidden"),
            Fetch::Retry(err) if !retried => {
                tracing::warn!("Fetching {} failed; retrying once", describe(&folder));
                tracing::debug!(folder, "Listing fetch failed: {err:#}");
                retried = true;
                tokio::time::sleep(retry_backoff).await;
            }
            Fetch::Retry(err) | Fetch::Fail(err) => {
                tracing::debug!(folder, "Listing fetch failed: {err:#}");
                return Err(err);
            }
        }
    }
}

async fn fetch_listing(client: &reqwest::Client, folder: &str) -> Fetch {
    let what = describe(folder);
    let mut response = match client
        .get(folder_url(folder))
        .timeout(LISTING_TIMEOUT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            return Fetch::Retry(anyhow::Error::from(err).context(format!("GET {what} failed")));
        }
    };
    let status = response.status();
    if matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
        return Fetch::Gone;
    }
    if status.is_server_error() {
        return Fetch::Retry(anyhow!("GET {what} returned {status}"));
    }
    if !status.is_success() {
        return Fetch::Fail(anyhow!("GET {what} returned {status}"));
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_LISTING_BYTES {
                    return Fetch::Fail(anyhow!("{what} is larger than {MAX_LISTING_BYTES} bytes"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                return Fetch::Retry(
                    anyhow::Error::from(err).context(format!("reading {what} failed")),
                );
            }
        }
    }
    tracing::debug!(folder, bytes = body.len(), "Listing fetched");
    Fetch::Page(String::from_utf8_lossy(&body).into_owned())
}

/// Entry rows seen and skipped, over all listings of a capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowCount {
    entries: usize,
    skipped: usize,
}

impl RowCount {
    fn add(&mut self, other: RowCount) {
        self.entries += other.entries;
        self.skipped += other.skipped;
    }

    /// Isolated malformed rows are skipped, but the capture fails, so the previous snapshot is
    /// kept, if none could be parsed, or if more than 5% of the rows (at least 1) or more than
    /// 20 were skipped.
    fn check(self) -> Result<()> {
        let RowCount { entries, skipped } = self;
        if skipped > 0 && skipped == entries {
            bail!("none of the {entries} listing rows could be parsed");
        }
        if skipped > (entries / 20).clamp(1, 20) {
            bail!("{skipped} of {entries} listing rows unparsable");
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Listing {
    submissions: Vec<Submission>,
    /// Subfolder names.
    folders: Vec<String>,
    rows: RowCount,
}

/// Parses one Apache fancy-index page of `folder`. The "Parent Directory" row is ignored, as
/// are files that are not package tarballs. Malformed rows are logged and counted as skipped.
fn parse_listing(html: &str, folder: &str, request_time: DateTime<Utc>) -> Result<Listing> {
    if !html.contains("<title>Index of /") {
        bail!("not a directory listing");
    }
    let mut listing = Listing::default();
    for line in html.lines().map(str::trim_start) {
        if !line.starts_with("<tr><td") {
            continue;
        }
        let Some(caps) = listing_row_regex().captures(line) else {
            listing.rows.entries += 1;
            listing.rows.skipped += 1;
            tracing::warn!("Skipping a malformed listing row");
            tracing::debug!(folder, "Malformed row: {line:?}");
            continue;
        };
        let href = &caps[1];
        // "Parent Directory" links to an absolute path.
        if href.starts_with('/') {
            continue;
        }
        listing.rows.entries += 1;
        match parse_row(href, &caps[2], &caps[3], folder, request_time) {
            Ok(Row::Folder(name)) => listing.folders.push(name),
            Ok(Row::Submission(submission)) => listing.submissions.push(submission),
            Ok(Row::Other) => {}
            Err(err) => {
                listing.rows.skipped += 1;
                tracing::warn!("Skipping an unparsable listing row");
                tracing::debug!(folder, "Unparsable row: {err:#}");
            }
        }
    }
    Ok(listing)
}

#[derive(Debug, PartialEq)]
enum Row {
    Folder(String),
    Submission(Submission),
    /// Files that are not package tarballs.
    Other,
}

fn parse_row(
    href: &str,
    modified: &str,
    size: &str,
    folder: &str,
    request_time: DateTime<Utc>,
) -> Result<Row> {
    let target = percent_decode(&href.replace("&amp;", "&"))?;
    let (name, is_folder) = match target.strip_suffix('/') {
        Some(name) => (name, true),
        None => (target.as_str(), false),
    };
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        bail!("unexpected link {href:?}");
    }
    if is_folder {
        return Ok(Row::Folder(name.to_owned()));
    }
    let Some(caps) = package_file_regex().captures(name) else {
        return Ok(Row::Other);
    };
    let modified = NaiveDateTime::parse_from_str(modified.trim(), "%Y-%m-%d %H:%M")
        .with_context(|| format!("unparsable time {modified:?}"))?;
    let file_bytes =
        approximate_bytes(size).with_context(|| format!("unparsable size {size:?}"))?;
    Ok(Row::Submission(Submission {
        request_time,
        folder: folder.to_owned(),
        file_time: vienna_to_utc(modified),
        file_bytes,
        pkg_name: caps[1].to_owned(),
        pkg_version: caps[2].to_owned(),
    }))
}

/// Decodes `%XX` escapes in a link target.
pub fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3).context("truncated percent escape")?;
            decoded.push(u8::from_str_radix(hex, 16).context("invalid percent escape")?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).context("link is not UTF-8")
}

/// Parses a listing size like `512`, `74K`, `1.0M` or `2.1G` (powers of 1024). Apache rounds
/// these, so `file_bytes` is only approximate (within a few percent).
fn approximate_bytes(size: &str) -> Option<usize> {
    let size = size.trim();
    let (number, unit) = match size.char_indices().last()? {
        (i, 'K') => (&size[..i], 1 << 10),
        (i, 'M') => (&size[..i], 1 << 20),
        (i, 'G') => (&size[..i], 1 << 30),
        _ => (size, 1),
    };
    let number: f64 = number
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite() && *n >= 0.0)?;
    // Sizes are far below 2^52, so the conversion is exact enough.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((number * f64::from(unit)).round() as usize)
}

/// Converts a Vienna wall-clock time (the listings' time zone, with DST) to UTC.
///
/// Checked against HTTPS Last-Modified: listing `2026-06-14 08:30` is ACEP's 06:30:14Z
/// (summer, +2) and `2026-12-15 22:41` is RcensusPkg's 21:41:31Z (winter, +1). An ambiguous
/// time (autumn fall-back hour) maps to its earlier instant; a time in the spring-forward gap
/// is shifted one hour forward.
pub fn vienna_to_utc(wall_clock: NaiveDateTime) -> DateTime<Utc> {
    wall_clock
        .and_local_timezone(Vienna)
        .earliest()
        .or_else(|| {
            (wall_clock + TimeDelta::hours(1))
                .and_local_timezone(Vienna)
                .earliest()
        })
        .map_or_else(|| wall_clock.and_utc(), |t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = include_str!("../tests/fixtures/incoming_root.html");
    const WAITING: &str = include_str!("../tests/fixtures/incoming_waiting.html");

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn vienna(s: &str) -> DateTime<Utc> {
        vienna_to_utc(NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap())
    }

    #[test]
    fn listing_times_are_vienna_local_time() {
        // Listing time vs. HTTPS Last-Modified (to the minute).
        assert_eq!(vienna("2026-06-14 08:30"), utc("2026-06-14T06:30:00Z")); // ACEP, summer
        assert_eq!(vienna("2024-08-16 11:10"), utc("2024-08-16T09:10:00Z")); // AATtools, summer
        assert_eq!(vienna("2026-12-15 22:41"), utc("2026-12-15T21:41:00Z")); // RcensusPkg
        assert_eq!(vienna("2026-11-17 11:30"), utc("2026-11-17T10:30:00Z")); // ACWR, winter
    }

    #[test]
    fn vienna_dst_transitions() {
        // 2026-03-29 02:00 CET -> 03:00 CEST: 02:30 does not exist and is shifted forward.
        assert_eq!(vienna("2026-03-29 02:30"), utc("2026-03-29T01:30:00Z"));
        assert!(vienna("2026-03-29 01:59") < vienna("2026-03-29 02:30"));
        assert!(vienna("2026-03-29 02:30") < vienna("2026-03-29 03:31"));
        // 2026-10-25 03:00 CEST -> 02:00 CET: 02:30 occurs twice; the first is CEST.
        assert_eq!(vienna("2026-10-25 02:30"), utc("2026-10-25T00:30:00Z"));
    }

    #[test]
    fn parses_folder_listing() {
        let listing = parse_listing(ROOT, "", Utc::now()).unwrap();
        assert_eq!(listing.folders, ["KH", "KL", "newbies", "waiting"]);
        assert!(listing.submissions.is_empty());
        // The parent directory row is not counted.
        assert_eq!(
            listing.rows,
            RowCount {
                entries: 4,
                skipped: 0
            }
        );
    }

    #[test]
    fn parses_file_listing() {
        let request_time = utc("2026-12-23T00:00:00Z");
        let listing = parse_listing(WAITING, "waiting", request_time).unwrap();
        assert!(listing.folders.is_empty());
        assert_eq!(listing.rows.skipped, 0);
        assert_eq!(
            listing.submissions[0],
            Submission {
                request_time,
                folder: "waiting".to_owned(),
                file_time: utc("2026-12-15T21:41:00Z"),
                file_bytes: 74 * 1024,
                pkg_name: "RcensusPkg".to_owned(),
                pkg_version: "0.1.6".to_owned(),
            }
        );
        let found: Vec<_> = listing
            .submissions
            .iter()
            .map(|s| (s.pkg_name.as_str(), s.pkg_version.as_str(), s.file_bytes))
            .collect();
        assert_eq!(
            found,
            [
                ("RcensusPkg", "0.1.6", 75_776),
                ("appauth", "0.13.3", 659_456),
                ("frailtypack", "3.9.1", 3_670_016),
            ]
        );
    }

    fn row(href: &str, modified: &str, size: &str) -> String {
        format!(
            r#"<tr><td valign="top"><img src="/icons/compressed.gif" alt="[   ]"></td><td><a href="{href}">{href}</a></td><td align="right">{modified}  </td><td align="right">{size}</td><td>&nbsp;</td></tr>"#
        )
    }

    /// A listing page with `good` tarballs and `bad` malformed rows.
    fn page(good: usize, bad: usize) -> String {
        let mut lines = vec!["<title>Index of /incoming/x</title>".to_owned()];
        lines.extend((0..good).map(|i| row(&format!("p{i}_1.0.tar.gz"), "2026-12-15 22:41", "1K")));
        lines.extend((0..bad).map(|i| match i % 3 {
            0 => "<tr><td>garbage</td></tr>".to_owned(),
            1 => row("bad_1.0.tar.gz", "yesterday", "1K"),
            _ => row("bad_1.0.tar.gz", "2026-12-15 22:41", "lots"),
        }));
        lines.join("\n")
    }

    fn rows(html: &str) -> RowCount {
        parse_listing(html, "x", Utc::now()).unwrap().rows
    }

    #[test]
    fn skips_other_files_and_malformed_rows() {
        let html = [
            "<title>Index of /incoming/x</title>".to_owned(),
            row("README.txt", "2026-12-15 22:41", "1K"),
            row("sub%20dir/", "2026-12-15 22:41", "  - "),
            row("../", "2026-12-15 22:41", "  - "),
            row("a/b_1.0.tar.gz", "2026-12-15 22:41", "1K"),
            row("pkg%2Bx_1.0.tar.gz", "2026-12-15 22:41", "512"),
        ]
        .join("\n");
        let listing = parse_listing(&html, "x", Utc::now()).unwrap();
        assert_eq!(listing.folders, ["sub dir"]);
        assert_eq!(listing.submissions.len(), 1);
        assert_eq!(listing.submissions[0].pkg_name, "pkg+x");
        assert_eq!(listing.submissions[0].file_bytes, 512);
        assert_eq!(
            listing.rows,
            RowCount {
                entries: 5,
                skipped: 2
            }
        );
    }

    #[test]
    fn rejects_pages_that_are_not_listings() {
        assert!(parse_listing("<html>Service unavailable</html>", "", Utc::now()).is_err());
    }

    #[test]
    fn isolated_malformed_rows_are_tolerated() {
        RowCount::default().check().unwrap();
        rows(&page(3, 1)).check().unwrap();
        // 2 of 40 rows is 5%.
        rows(&page(38, 2)).check().unwrap();
        // An empty folder with one odd row (an empty queue is fine).
        let empty = RowCount {
            entries: 2,
            skipped: 1,
        };
        empty.check().unwrap();
    }

    #[test]
    fn too_many_malformed_rows_fail() {
        assert_eq!(rows(&page(37, 3)).skipped, 3);
        assert!(rows(&page(37, 3)).check().is_err());
        assert!(rows(&page(0, 1)).check().is_err());
        assert!(rows(&page(1000, 20)).check().is_ok());
        assert!(rows(&page(1000, 21)).check().is_err());
    }

    #[test]
    fn approximate_sizes() {
        assert_eq!(approximate_bytes("512"), Some(512));
        assert_eq!(approximate_bytes(" 74K"), Some(74 * 1024));
        assert_eq!(approximate_bytes("1.0M"), Some(1 << 20));
        assert_eq!(approximate_bytes("3.5M"), Some(3_670_016));
        assert_eq!(approximate_bytes("1.5G"), Some(1_610_612_736));
        assert_eq!(approximate_bytes("  - "), None);
        assert_eq!(approximate_bytes("K"), None);
        assert_eq!(approximate_bytes("-1K"), None);
        assert_eq!(approximate_bytes(""), None);
    }

    #[test]
    fn decodes_links() {
        assert_eq!(
            percent_decode("a%2Bb_1.0.tar.gz").unwrap(),
            "a+b_1.0.tar.gz"
        );
        assert_eq!(percent_decode("plain").unwrap(), "plain");
        assert!(percent_decode("bad%zz").is_err());
        assert!(percent_decode("bad%2").is_err());
        assert!(percent_decode("%ff").is_err());
    }

    #[test]
    fn urls() {
        assert_eq!(
            folder_url("").as_str(),
            "https://cran.r-project.org/incoming/"
        );
        assert_eq!(
            folder_url("KL/sub").as_str(),
            "https://cran.r-project.org/incoming/KL/sub/"
        );
        let sub = |folder: &str| Submission {
            request_time: DateTime::UNIX_EPOCH,
            folder: folder.to_owned(),
            file_time: DateTime::UNIX_EPOCH,
            file_bytes: 0,
            pkg_name: "RcensusPkg".to_owned(),
            pkg_version: "0.1.6".to_owned(),
        };
        assert_eq!(
            sub("waiting").url().as_str(),
            "https://cran.r-project.org/incoming/waiting/RcensusPkg_0.1.6.tar.gz"
        );
        assert_eq!(
            sub("").url().as_str(),
            "https://cran.r-project.org/incoming/RcensusPkg_0.1.6.tar.gz"
        );
        assert_eq!(
            sub("KL/a b").url().as_str(),
            "https://cran.r-project.org/incoming/KL/a%20b/RcensusPkg_0.1.6.tar.gz"
        );
    }

    /// What the fake fetcher answers for a folder, in order.
    #[derive(Clone, Copy)]
    enum Reply {
        Page(&'static str),
        Gone,
        Retry,
        Fail,
    }

    fn listing_page(rows: &[String]) -> String {
        let mut lines = vec!["<title>Index of /incoming/x</title>".to_owned()];
        lines.extend_from_slice(rows);
        lines.join("\n")
    }

    fn folder_row(name: &str) -> String {
        row(&format!("{name}/"), "2026-12-15 22:41", "  - ")
    }

    /// A fetcher answering from `script`, counting calls per folder.
    fn fake(
        script: &[(&str, &[Reply])],
    ) -> (Fetcher, Arc<std::sync::Mutex<HashMap<String, usize>>>) {
        let script: HashMap<String, Vec<Reply>> = script
            .iter()
            .map(|(folder, replies)| ((*folder).to_owned(), replies.to_vec()))
            .collect();
        let calls = Arc::new(std::sync::Mutex::new(HashMap::<String, usize>::new()));
        let counter = Arc::clone(&calls);
        let fetcher: Fetcher = Arc::new(move |folder: String| {
            let mut calls = counter.lock().unwrap();
            let n = calls.entry(folder.clone()).or_default();
            let reply = script[&folder][*n];
            *n += 1;
            let fetch = match reply {
                Reply::Page(page) => Fetch::Page(page.to_owned()),
                Reply::Gone => Fetch::Gone,
                Reply::Retry => Fetch::Retry(anyhow!("503")),
                Reply::Fail => Fetch::Fail(anyhow!("400")),
            };
            Box::pin(async move { fetch })
        });
        (fetcher, calls)
    }

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    async fn capture(
        script: &[(&str, &[Reply])],
    ) -> (Result<Vec<Submission>>, HashMap<String, usize>) {
        let (fetcher, calls) = fake(script);
        let result = list_incoming(fetcher, Utc::now(), Duration::ZERO).await;
        let calls = calls.lock().unwrap().clone();
        (result, calls)
    }

    fn root() -> &'static str {
        leak(listing_page(&[folder_row("a"), folder_row("b")]))
    }

    fn tarball(name: &str) -> &'static str {
        leak(listing_page(&[row(
            &format!("{name}_1.0.tar.gz"),
            "2026-12-15 22:41",
            "1K",
        )]))
    }

    fn names(submissions: &[Submission]) -> Vec<(&str, &str)> {
        let mut names: Vec<_> = submissions
            .iter()
            .map(|s| (s.folder.as_str(), s.pkg_name.as_str()))
            .collect();
        names.sort_unstable();
        names
    }

    #[tokio::test]
    async fn forbidden_or_gone_subfolders_are_skipped() {
        let (result, _) = capture(&[
            ("", &[Reply::Page(root())]),
            ("a", &[Reply::Gone]),
            ("b", &[Reply::Page(tarball("pb"))]),
        ])
        .await;
        assert_eq!(names(&result.unwrap()), [("b", "pb")]);
    }

    #[tokio::test]
    async fn failed_listings_are_retried_once() {
        let (result, calls) = capture(&[
            ("", &[Reply::Retry, Reply::Page(root())]),
            ("a", &[Reply::Retry, Reply::Page(tarball("pa"))]),
            ("b", &[Reply::Page(tarball("pb"))]),
        ])
        .await;
        assert_eq!(names(&result.unwrap()), [("a", "pa"), ("b", "pb")]);
        assert_eq!((calls[""], calls["a"], calls["b"]), (2, 2, 1));
    }

    #[tokio::test]
    async fn persistent_or_fatal_failures_fail_the_capture() {
        let (result, calls) = capture(&[
            ("", &[Reply::Page(root())]),
            ("a", &[Reply::Retry, Reply::Retry]),
            ("b", &[Reply::Page(tarball("pb"))]),
        ])
        .await;
        assert!(result.is_err());
        assert_eq!(calls["a"], 2);
        let (result, calls) = capture(&[
            ("", &[Reply::Page(root())]),
            ("a", &[Reply::Fail]),
            ("b", &[Reply::Page(tarball("pb"))]),
        ])
        .await;
        assert!(result.is_err());
        assert_eq!(calls["a"], 1);
        // The root must be there.
        let (result, _) = capture(&[("", &[Reply::Gone])]).await;
        assert!(result.is_err());
    }

    #[test]
    fn duplicates_keep_the_deeper_folder() {
        let sub = |folder: &str, name: &str, bytes: usize| Submission {
            request_time: DateTime::UNIX_EPOCH,
            folder: folder.to_owned(),
            file_time: utc("2026-12-15T21:41:00Z"),
            file_bytes: bytes,
            pkg_name: name.to_owned(),
            pkg_version: "1.0".to_owned(),
        };
        let (kept, duplicates) = dedupe(vec![
            sub("waiting", "p", 1),
            sub("KL/sub", "p", 1),
            sub("KL", "p", 1),
            // A different size is a different file.
            sub("newbies", "p", 2),
            sub("newbies", "q", 1),
        ]);
        assert_eq!(duplicates, 2);
        let folders: Vec<_> = kept
            .iter()
            .map(|s| (s.folder.as_str(), s.file_bytes))
            .collect();
        assert_eq!(folders, [("KL/sub", 1), ("newbies", 2), ("newbies", 1)]);
        assert_eq!(folder_depth(""), 0);
        assert_eq!(folder_depth("KL/sub"), 2);
    }

    #[test]
    fn find_prefers_the_most_recent_file() {
        let sub = |folder: &str, name: &str, time: &str| Submission {
            request_time: DateTime::UNIX_EPOCH,
            folder: folder.to_owned(),
            file_time: utc(time),
            file_bytes: 1,
            pkg_name: name.to_owned(),
            pkg_version: "1.0".to_owned(),
        };
        let snapshot = Snapshot {
            submissions: vec![
                sub("archive", "pkg", "2026-01-15T00:00:00Z"),
                sub("waiting", "pkg", "2026-01-16T00:00:00Z"),
                sub("waiting", "other", "2026-01-16T00:00:00Z"),
            ],
            ..Snapshot::empty()
        };
        assert_eq!(snapshot.find("pkg", "1.0").unwrap().folder, "waiting");
        assert!(snapshot.find("pkg", "2.0").is_none());
    }
}
