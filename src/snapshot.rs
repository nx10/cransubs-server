//! Capturing a snapshot of the package submissions in CRAN's incoming FTP folder.

use crate::{
    cran::{Enrichment, Publication},
    ftp::{self, Abort},
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, NaiveDateTime, SubsecRound, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize, Serializer};
use std::{sync::OnceLock, time::Duration};
use suppaftp::{FtpStream, list::ListParser};

const CRAN_ROOT: &str = "/incoming";
/// How many folder levels below `CRAN_ROOT` are listed.
const MAX_DEPTH: u32 = 2;

/// Hard limit for a whole capture. When it passes, the capture's sockets are shut down.
const CAPTURE_DEADLINE: Duration = Duration::from_mins(2);

fn package_file_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+)_(.+)\.tar\.gz$").unwrap())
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
    /// The absolute FTP path of the tarball.
    pub fn ftp_path(&self) -> String {
        let file = format!("{}_{}.tar.gz", self.pkg_name, self.pkg_version);
        if self.folder.is_empty() {
            format!("{CRAN_ROOT}/{file}")
        } else {
            format!("{CRAN_ROOT}/{}/{file}", self.folder)
        }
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

    /// Captures a fresh snapshot from CRAN's FTP server.
    ///
    /// Every network step is bounded by a timeout, and after `CAPTURE_DEADLINE` the capture
    /// is aborted, so the returned future always completes (see `ftp::session`). `abort` can
    /// also be triggered from elsewhere, e.g. on shutdown.
    pub async fn capture(abort: Abort) -> Result<Snapshot> {
        ftp::session(abort, CAPTURE_DEADLINE, (), capture_blocking).await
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

fn capture_blocking(ftp: &mut FtpStream) -> Result<Snapshot> {
    let capture_time = Utc::now();
    // No per-folder fallback: if this fails, the cache keeps the old data and retries.
    let submissions = list_recursive(ftp)?;

    Ok(Snapshot {
        capture_time: capture_time.round_subsecs(0),
        capture_duration: Utc::now()
            .signed_duration_since(capture_time)
            .num_milliseconds(),
        submissions,
    })
}

/// Lists everything below `CRAN_ROOT` with a single `LIST -R`.
fn list_recursive(ftp: &mut FtpStream) -> Result<Vec<Submission>> {
    let request_time = Utc::now().round_subsecs(0);
    let lines = ftp
        .list(Some(&format!("-R {CRAN_ROOT}")))
        .with_context(|| format!("LIST -R {CRAN_ROOT} failed"))?;
    parse_recursive_listing(&lines, request_time)?
        .context("LIST -R returned no folder headers (server ignored -R)")
}

/// How many unparsable entry lines a listing may have: isolated odd lines are skipped, but
/// more than 5% of the entry lines (at least 1) or more than 20 fail the capture.
fn max_skipped_lines(entry_lines: usize) -> usize {
    (entry_lines / 20).clamp(1, 20)
}

/// Parses `ls -lR` output: blocks of a `<folder>:` header, an optional `total N` line and
/// entry lines. Entries before the first header belong to `CRAN_ROOT`. Returns `None` if
/// there are no headers, i.e. the output is not recursive.
///
/// Blocks deeper than `MAX_DEPTH` are ignored. Unparsable entry lines are logged and skipped,
/// as are malformed headers within `MAX_DEPTH` together with their blocks. The listing is
/// rejected, so the capture fails and the previous snapshot is kept, if too many lines were
/// skipped (see `max_skipped_lines`) or if no entry line could be parsed at all.
fn parse_recursive_listing(
    lines: &[impl AsRef<str>],
    request_time: DateTime<Utc>,
) -> Result<Option<Vec<Submission>>> {
    enum Block<'a> {
        Listed(&'a str),
        TooDeep,
        Malformed,
    }
    let mut seen_header = false;
    let mut block = Block::Listed(CRAN_ROOT);
    let mut submissions = Vec::new();
    let mut entry_lines = 0;
    let mut skipped = 0;

    for line in lines {
        let line = line.as_ref();
        if let Some(header) = line.strip_suffix(':').filter(|h| h.starts_with(CRAN_ROOT)) {
            seen_header = true;
            block = if folder_depth(header) > MAX_DEPTH {
                Block::TooDeep
            } else if is_valid_folder(header) {
                Block::Listed(header)
            } else {
                tracing::warn!("Skipping block of malformed folder header {line:?}");
                entry_lines += 1;
                skipped += 1;
                Block::Malformed
            };
            continue;
        }
        if line.trim().is_empty() || line.starts_with("total ") {
            continue;
        }
        let folder = match block {
            Block::Listed(folder) => folder,
            Block::TooDeep => continue,
            Block::Malformed => {
                entry_lines += 1;
                skipped += 1;
                continue;
            }
        };
        entry_lines += 1;
        match parse_list_line(line, folder, request_time) {
            Ok(ListEntry::Submission(submission)) => submissions.push(submission),
            Ok(ListEntry::Folder | ListEntry::Other) => {}
            Err(err) => {
                skipped += 1;
                tracing::warn!("Skipping line in {folder}: {err:#}");
            }
        }
    }

    if skipped > 0 && skipped == entry_lines {
        bail!("none of the {entry_lines} entry lines could be parsed");
    }
    if skipped > max_skipped_lines(entry_lines) {
        bail!("{skipped} of {entry_lines} entry lines unparsable");
    }
    Ok(seen_header.then_some(submissions))
}

/// Whether `folder` is `CRAN_ROOT` or a plain path below it (no empty, `.` or `..` parts).
fn is_valid_folder(folder: &str) -> bool {
    folder == CRAN_ROOT
        || folder
            .strip_prefix(CRAN_ROOT)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| {
                rest.split('/')
                    .all(|part| !part.trim().is_empty() && part != "." && part != "..")
            })
}

#[derive(Debug, PartialEq)]
enum ListEntry {
    /// Folders show up again as headers of their own `LIST -R` blocks.
    Folder,
    Submission(Submission),
    /// Symlinks and files that are not package tarballs.
    Other,
}

/// Parses one line of a `LIST` of `folder` (an absolute path below `CRAN_ROOT`).
fn parse_list_line(line: &str, folder: &str, request_time: DateTime<Utc>) -> Result<ListEntry> {
    // CRAN's server sends `ls -l` lines. `File::from_str` would fall back to reading any
    // unparsable line as a bare file name, so only the POSIX format is accepted.
    let file =
        ListParser::parse_posix(line).with_context(|| format!("unparsable LIST line {line:?}"))?;
    if file.is_directory() {
        return Ok(ListEntry::Folder);
    }
    if !file.is_file() {
        return Ok(ListEntry::Other);
    }
    let Some(caps) = package_file_regex().captures(file.name()) else {
        return Ok(ListEntry::Other);
    };

    // suppaftp reads the LIST time as UTC; take the naive wall-clock time and reinterpret it.
    let wall_clock = DateTime::<Utc>::from(file.modified()).naive_utc();

    Ok(ListEntry::Submission(Submission {
        request_time,
        folder: relative_folder(folder).to_owned(),
        file_time: ftp_time_to_utc(wall_clock),
        file_bytes: file.size(),
        pkg_name: caps[1].to_owned(),
        pkg_version: caps[2].to_owned(),
    }))
}

/// Strips `CRAN_ROOT`: `/incoming/pretest/x` becomes `pretest/x`, `/incoming` becomes empty.
fn relative_folder(folder: &str) -> &str {
    folder
        .strip_prefix(CRAN_ROOT)
        .map_or(folder, |rest| rest.trim_start_matches('/'))
}

/// How many levels below `CRAN_ROOT` a folder is: `/incoming` is 0, `/incoming/a/b` is 2.
fn folder_depth(folder: &str) -> u32 {
    let relative = relative_folder(folder);
    if relative.is_empty() {
        0
    } else {
        u32::try_from(relative.split('/').count()).unwrap_or(u32::MAX)
    }
}

/// Converts a time from CRAN's FTP server (`LIST` or `MDTM`) to UTC.
///
/// The server reports a fixed UTC+1 all year, without DST: checked against HTTPS
/// Last-Modified, e.g. ACEP 2026-06-14 06:30:14Z has MDTM 07:30:14 and LIST `Jun 14 07:30`.
pub fn ftp_time_to_utc(wall_clock: NaiveDateTime) -> DateTime<Utc> {
    let offset = FixedOffset::east_opt(3600).expect("valid offset");
    offset
        .from_local_datetime(&wall_clock)
        .single()
        .map_or_else(|| wall_clock.and_utc(), |t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn ftp(s: &str) -> DateTime<Utc> {
        ftp_time_to_utc(NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap())
    }

    fn rfc3339(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn ftp_times_are_utc_plus_one_in_summer() {
        // MDTM vs. HTTPS Last-Modified of files under /pub/R/src/contrib.
        assert_eq!(ftp("2024-08-16 10:10:08"), rfc3339("2024-08-16T09:10:08Z")); // AATtools
        assert_eq!(ftp("2025-07-16 19:20:06"), rfc3339("2025-07-16T18:20:06Z")); // ACDm
        assert_eq!(ftp("2026-06-14 07:30:14"), rfc3339("2026-06-14T06:30:14Z")); // ACEP
    }

    #[test]
    fn ftp_times_are_utc_plus_one_in_winter() {
        assert_eq!(ftp("2026-11-20 09:13:59"), rfc3339("2026-11-20T08:13:59Z")); // DemogAnr
        assert_eq!(ftp("2024-01-15 06:02:00"), utc(2024, 1, 15, 5, 2));
    }

    #[test]
    fn ftp_times_ignore_dst_transitions() {
        // 02:30 does not exist in Vienna on 2026-03-29 and occurs twice on 2026-10-25; the
        // FTP server's fixed offset has neither problem.
        assert_eq!(ftp("2026-03-29 02:30:00"), utc(2026, 3, 29, 1, 30));
        assert_eq!(ftp("2026-10-25 02:30:00"), utc(2026, 10, 25, 1, 30));
        assert!(ftp("2026-03-29 01:59:00") < ftp("2026-03-29 02:30:00"));
    }

    #[test]
    fn parses_summer_list_time() {
        // ACEP's LIST line shows `Jun 14 07:30` for 2026-06-14 06:30:14Z.
        let line = "-rw-r--r--    1 1027     1001        42 Jun 14 07:30 ACEP_1.0.tar.gz";
        let ListEntry::Submission(sub) = parse_list_line(line, "/incoming", Utc::now()).unwrap()
        else {
            panic!("expected a submission");
        };
        let t = sub.file_time;
        assert_eq!((t.month(), t.day(), t.hour(), t.minute()), (6, 14, 6, 30));
    }

    #[test]
    fn parses_submission_with_year() {
        let request_time = utc(2024, 2, 1, 12, 0);
        let line =
            "-rw-r--r--    1 1027     1001      1234567 Jan 15  2024 mypkg.data_1.2-3.tar.gz";
        let entry = parse_list_line(line, "/incoming/pretest/sub", request_time).unwrap();
        assert_eq!(
            entry,
            ListEntry::Submission(Submission {
                request_time,
                folder: "pretest/sub".to_owned(),
                // midnight at the FTP server time (UTC+1)
                file_time: utc(2024, 1, 14, 23, 0),
                file_bytes: 1_234_567,
                pkg_name: "mypkg.data".to_owned(),
                pkg_version: "1.2-3".to_owned(),
            })
        );
    }

    #[test]
    fn parses_submission_with_time_of_day() {
        let line = "-rw-r--r--    1 1027     1001        42 Jan 15 06:02 pkg_0.1.tar.gz";
        let ListEntry::Submission(sub) = parse_list_line(line, "/incoming", Utc::now()).unwrap()
        else {
            panic!("expected a submission");
        };
        assert_eq!(sub.folder, "");
        assert_eq!(
            (sub.pkg_name.as_str(), sub.pkg_version.as_str()),
            ("pkg", "0.1")
        );
        assert_eq!(sub.file_bytes, 42);
        // 06:02 at UTC+1
        let t = sub.file_time;
        assert_eq!((t.month(), t.day(), t.hour(), t.minute()), (1, 15, 5, 2));
    }

    #[test]
    fn parses_folders_and_skips_other_files() {
        let t = Utc::now();
        let dir = "drwxr-xr-x    2 1027     1001         4096 Nov 27 06:02 pretest";
        assert_eq!(
            parse_list_line(dir, "/incoming", t).unwrap(),
            ListEntry::Folder
        );
        let other = "-rw-r--r--    1 1027     1001          10 Nov 27 06:02 README";
        assert_eq!(
            parse_list_line(other, "/incoming", t).unwrap(),
            ListEntry::Other
        );
    }

    #[test]
    fn parses_recursive_listing() {
        let request_time = utc(2024, 2, 1, 12, 0);
        let listing = [
            "/incoming:",
            "total 12",
            "drwxr-xr-x    3 1027     1001         4096 Jan 15  2024 KH",
            "-rw-r--r--    1 1027     1001          100 Jan 15  2024 README.txt",
            "-rw-r--r--    1 1027     1001          200 Jan 15  2024 top_1.0.tar.gz",
            "",
            "/incoming/KH:",
            "total 8",
            "drwxr-xr-x    3 1027     1001         4096 Jan 15  2024 sub",
            "lrwxrwxrwx    1 1027     1001           17 Jan 15  2024 link_1.0.tar.gz -> ../top_1.0.tar.gz",
            "-rw-r--r--    1 1027     1001          300 Jan 15  2024 kh_2.0.tar.gz",
            "",
            "/incoming/KH/sub:",
            "drwxr-xr-x    2 1027     1001         4096 Jan 15  2024 deeper",
            "-rw-r--r--    1 1027     1001          400 Jan 15  2024 deep_3.0.tar.gz",
            "",
            "/incoming/KH/sub/deeper:",
            "total 4",
            "-rw-r--r--    1 1027     1001          500 Jan 15  2024 toodeep_4.0.tar.gz",
        ];
        let submissions = parse_recursive_listing(&listing, request_time)
            .unwrap()
            .expect("listing has headers");
        let found: Vec<_> = submissions
            .iter()
            .map(|s| (s.folder.as_str(), s.pkg_name.as_str(), s.file_bytes))
            .collect();
        assert_eq!(
            found,
            [("", "top", 200), ("KH", "kh", 300), ("KH/sub", "deep", 400)]
        );
        assert!(submissions.iter().all(|s| s.request_time == request_time));
        assert!(
            submissions
                .iter()
                .all(|s| s.file_time == utc(2024, 1, 14, 23, 0))
        );
    }

    #[test]
    fn recursive_listing_without_headers_is_rejected() {
        let listing = ["-rw-r--r--    1 1027     1001          200 Jan 15  2024 top_1.0.tar.gz"];
        assert!(
            parse_recursive_listing(&listing, Utc::now())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recursive_listing_keeps_root_entries_before_the_first_header() {
        let listing = [
            "-rw-r--r--    1 1027     1001          200 Jan 15  2024 top_1.0.tar.gz",
            "drwxr-xr-x    3 1027     1001         4096 Jan 15  2024 KH",
            "",
            "/incoming/KH:",
            "-rw-r--r--    1 1027     1001          300 Jan 15  2024 kh_2.0.tar.gz",
        ];
        let submissions = parse_recursive_listing(&listing, Utc::now())
            .unwrap()
            .unwrap();
        let found: Vec<_> = submissions
            .iter()
            .map(|s| (s.folder.as_str(), s.pkg_name.as_str()))
            .collect();
        assert_eq!(found, [("", "top"), ("KH", "kh")]);
    }

    const BAD_LINES: [&str; 2] = [
        "this is not a LIST line",
        "-rw-r--r--    1 1027     1001          200 Xyz 15  2024 badmonth_1.0.tar.gz",
    ];

    /// A `/incoming` listing with `good` tarballs and `bad` unparsable lines.
    fn listing(good: usize, bad: usize) -> Vec<String> {
        let mut lines = vec!["/incoming:".to_owned()];
        lines.extend((0..good).map(|i| {
            format!("-rw-r--r--    1 1027     1001          200 Jan 15  2024 p{i}_1.0.tar.gz")
        }));
        lines.extend((0..bad).map(|i| BAD_LINES[i % 2].to_owned()));
        lines
    }

    #[test]
    fn recursive_listing_skips_isolated_unparsable_lines() {
        for bad in BAD_LINES {
            assert!(
                parse_list_line(bad, "/incoming", Utc::now()).is_err(),
                "{bad}"
            );
        }
        let few = parse_recursive_listing(&listing(3, 1), Utc::now());
        assert_eq!(few.unwrap().unwrap().len(), 3);
        // 2 of 40 entry lines is 5%.
        let some = parse_recursive_listing(&listing(38, 2), Utc::now());
        assert_eq!(some.unwrap().unwrap().len(), 38);
    }

    #[test]
    fn recursive_listing_with_only_unparsable_lines_fails() {
        assert!(parse_recursive_listing(&listing(0, 1), Utc::now()).is_err());
        assert!(parse_recursive_listing(&listing(0, 3), Utc::now()).is_err());
    }

    #[test]
    fn empty_queue_with_an_odd_line_succeeds() {
        // Folder lines parsed fine, so one odd line does not fail the capture.
        let lines = [
            "/incoming:",
            "drwxr-xr-x    2 1027     1001         4096 Nov 27 06:02 pretest",
            "this is not a LIST line",
            "",
            "/incoming/pretest:",
            "total 0",
        ];
        let empty = parse_recursive_listing(&lines, Utc::now())
            .unwrap()
            .unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn recursive_listing_with_many_unparsable_lines_fails() {
        // More than 5%.
        assert!(parse_recursive_listing(&listing(37, 3), Utc::now()).is_err());
        // More than 20, although below 5%.
        assert!(parse_recursive_listing(&listing(1000, 20), Utc::now()).is_ok());
        assert!(parse_recursive_listing(&listing(1000, 21), Utc::now()).is_err());
        assert_eq!(max_skipped_lines(0), 1);
        assert_eq!(max_skipped_lines(100), 5);
        assert_eq!(max_skipped_lines(10_000), 20);
    }

    /// `listing(good, 0)` followed by a block with `header` and `entries` tarballs.
    fn with_block(good: usize, header: &str, entries: usize) -> Vec<String> {
        let mut lines = listing(good, 0);
        lines.push(header.to_owned());
        lines.extend((0..entries).map(|i| {
            format!("-rw-r--r--    1 1027     1001          200 Jan 15  2024 b{i}_1.0.tar.gz")
        }));
        lines
    }

    #[test]
    fn malformed_header_skips_its_block() {
        for header in [
            "/incoming//KH:",
            "/incoming/KH/:",
            "/incoming/./KH:",
            "/incomingfoo:",
            "/incoming/../etc:",
        ] {
            // The header and its 2 lines are 3 skipped lines of 103: within 5%.
            let parsed = parse_recursive_listing(&with_block(100, header, 2), Utc::now());
            let submissions = parsed.unwrap().unwrap();
            assert_eq!(submissions.len(), 100, "{header}");
            assert!(submissions.iter().all(|s| s.pkg_name.starts_with('p')));
            // With a big block, too many lines are skipped.
            let parsed = parse_recursive_listing(&with_block(100, header, 10), Utc::now());
            assert!(parsed.is_err(), "{header}");
        }
        assert!(is_valid_folder("/incoming"));
        assert!(is_valid_folder("/incoming/KH/sub"));
    }

    #[test]
    fn malformed_header_deeper_than_max_depth_is_ignored() {
        // Depth 3, so the block is ignored without validating or counting it.
        let lines = with_block(3, "/incoming/KH/sub/../x:", 50);
        let submissions = parse_recursive_listing(&lines, Utc::now())
            .unwrap()
            .unwrap();
        assert_eq!(submissions.len(), 3);
    }

    #[test]
    fn find_prefers_the_most_recent_file() {
        let listing = [
            "/incoming/archive:",
            "-rw-r--r--    1 1027     1001          200 Jan 15  2024 pkg_1.0.tar.gz",
            "/incoming/waiting:",
            "-rw-r--r--    1 1027     1001          300 Jan 16  2024 pkg_1.0.tar.gz",
            "-rw-r--r--    1 1027     1001          300 Jan 16  2024 other_1.0.tar.gz",
        ];
        let snapshot = Snapshot {
            submissions: parse_recursive_listing(&listing, Utc::now())
                .unwrap()
                .unwrap(),
            ..Snapshot::empty()
        };
        assert_eq!(snapshot.find("pkg", "1.0").unwrap().folder, "waiting");
        assert!(snapshot.find("pkg", "2.0").is_none());
        assert_eq!(
            snapshot.find("other", "1.0").unwrap().ftp_path(),
            "/incoming/waiting/other_1.0.tar.gz"
        );
    }

    #[test]
    fn folder_depth_counts_levels_below_root() {
        assert_eq!(folder_depth("/incoming"), 0);
        assert_eq!(folder_depth("/incoming/KH"), 1);
        assert_eq!(folder_depth("/incoming/KH/sub"), 2);
        assert_eq!(folder_depth("/incoming/KH/sub/deeper"), 3);
    }

    #[test]
    fn relative_folder_strips_root() {
        assert_eq!(relative_folder("/incoming"), "");
        assert_eq!(relative_folder("/incoming/pretest"), "pretest");
        assert_eq!(relative_folder("/incoming/pretest/x"), "pretest/x");
    }
}
