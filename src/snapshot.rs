//! Capturing a snapshot of the package submissions in CRAN's incoming FTP folder.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, SubsecRound, TimeDelta, Utc};
use chrono_tz::Europe::Vienna;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{Shutdown, SocketAddr, TcpStream},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};
use suppaftp::{FtpError, FtpStream, list::File};

const CRAN_HOST: &str = "cran.r-project.org:21";
const CRAN_ROOT: &str = "/incoming";
const CRAN_USER: &str = "anonymous";
const CRAN_PASSWORD: &str = "anonymous";
/// How many folder levels below `CRAN_ROOT` are listed.
const MAX_DEPTH: u32 = 2;

/// Timeout for the DNS lookup and for each TCP connect (control and data connections).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Read/write timeout on every socket: a server that stops sending fails the capture.
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard limit for a whole capture. When it passes, the capture's sockets are shut down.
const CAPTURE_DEADLINE: Duration = Duration::from_mins(2);

fn package_file_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+)_(.+)\.tar\.gz$").unwrap())
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Submission {
    request_time: DateTime<Utc>,
    folder: String,
    file_time: DateTime<Utc>,
    file_bytes: usize,
    pkg_name: String,
    pkg_version: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    capture_time: DateTime<Utc>,
    capture_duration: i64,
    submissions: Vec<Submission>,
}

impl Snapshot {
    /// A snapshot without submissions, served until the first capture succeeds.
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

    /// Captures a fresh snapshot from CRAN's FTP server.
    ///
    /// Every network step is bounded by a timeout, and after `CAPTURE_DEADLINE` the capture
    /// is aborted, so the returned future always completes. `abort` can also be triggered
    /// from elsewhere, e.g. on shutdown. The blocking FTP work has finished by the time this
    /// returns, even on error, so captures never overlap.
    pub async fn capture(abort: Abort) -> Result<Snapshot> {
        let addrs: Vec<SocketAddr> =
            tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host(CRAN_HOST))
                .await
                .context("DNS lookup timed out")?
                .context("DNS lookup failed")?
                .collect();

        let mut task = tokio::task::spawn_blocking({
            let abort = abort.clone();
            move || capture_blocking(&addrs, &abort)
        });

        if let Ok(joined) = tokio::time::timeout(CAPTURE_DEADLINE, &mut task).await {
            return joined.context("capture task panicked")?;
        }
        abort.abort();
        // Shutting down the sockets unblocks the task promptly; wait for it anyway.
        let _ = task.await;
        bail!("capture exceeded the deadline of {CAPTURE_DEADLINE:?}")
    }
}

/// Lets another thread stop a running capture by shutting down its sockets, which makes any
/// blocking read or write on them return immediately.
#[derive(Clone, Debug, Default)]
pub struct Abort(Arc<Mutex<AbortState>>);

#[derive(Debug, Default)]
struct AbortState {
    aborted: bool,
    control: Option<TcpStream>,
    data: Option<TcpStream>,
}

#[derive(Clone, Copy)]
enum Connection {
    Control,
    Data,
}

impl Abort {
    pub fn abort(&self) {
        let mut state = self.lock();
        state.aborted = true;
        for socket in [state.control.take(), state.data.take()]
            .into_iter()
            .flatten()
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn is_aborted(&self) -> bool {
        self.lock().aborted
    }

    /// Remembers a clone of `socket` so `abort` can shut it down. Fails if already aborted.
    fn track(&self, socket: &TcpStream, kind: Connection) -> io::Result<()> {
        let mut state = self.lock();
        if state.aborted {
            return Err(io::Error::other("capture aborted"));
        }
        let slot = match kind {
            Connection::Control => &mut state.control,
            Connection::Data => &mut state.data,
        };
        *slot = Some(socket.try_clone()?);
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, AbortState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Opens a TCP connection with connect and read/write timeouts, registered with `abort`.
fn open_connection(addr: SocketAddr, abort: &Abort, kind: Connection) -> io::Result<TcpStream> {
    let socket = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))?;
    abort.track(&socket, kind)?;
    Ok(socket)
}

fn connect(addrs: &[SocketAddr], abort: &Abort) -> Result<FtpStream> {
    let mut last_error = None;
    for &addr in addrs {
        match open_connection(addr, abort, Connection::Control) {
            Ok(socket) => {
                let data_abort = abort.clone();
                let ftp =
                    FtpStream::connect_with_stream(socket)?.passive_stream_builder(move |addr| {
                        open_connection(addr, &data_abort, Connection::Data)
                            .map_err(FtpError::ConnectionError)
                    });
                return Ok(ftp);
            }
            Err(err) => last_error = Some(err),
        }
    }
    match last_error {
        Some(err) => Err(err).with_context(|| format!("could not connect to {CRAN_HOST}")),
        None => bail!("{CRAN_HOST} did not resolve to any address"),
    }
}

fn capture_blocking(addrs: &[SocketAddr], abort: &Abort) -> Result<Snapshot> {
    let mut ftp = connect(addrs, abort)?;
    ftp.login(CRAN_USER, CRAN_PASSWORD)?;

    let capture_time = Utc::now();
    let submissions = match list_recursive(&mut ftp) {
        Ok(Some(submissions)) => submissions,
        Ok(None) => {
            tracing::warn!("LIST -R returned no folder headers; crawling folder by folder");
            crawl_folders(&mut ftp, abort)?
        }
        Err(err) if !abort.is_aborted() => {
            tracing::warn!("LIST -R failed ({err:#}); crawling folder by folder");
            crawl_folders(&mut ftp, abort)?
        }
        Err(err) => return Err(err),
    };

    let _ = ftp.quit();

    Ok(Snapshot {
        capture_time: capture_time.round_subsecs(0),
        capture_duration: Utc::now()
            .signed_duration_since(capture_time)
            .num_milliseconds(),
        submissions,
    })
}

/// Lists everything below `CRAN_ROOT` with a single `LIST -R`, which is much faster than one
/// `LIST` per folder. Returns `None` if the server ignored `-R`.
fn list_recursive(ftp: &mut FtpStream) -> Result<Option<Vec<Submission>>> {
    let request_time = Utc::now().round_subsecs(0);
    let lines = ftp
        .list(Some(&format!("-R {CRAN_ROOT}")))
        .with_context(|| format!("LIST -R {CRAN_ROOT} failed"))?;
    parse_recursive_listing(&lines, request_time)
}

/// Parses `ls -lR` output: blocks of a `<folder>:` header, an optional `total N` line and
/// entry lines. Returns `None` if there are no headers, i.e. the output is not recursive.
fn parse_recursive_listing(
    lines: &[impl AsRef<str>],
    request_time: DateTime<Utc>,
) -> Result<Option<Vec<Submission>>> {
    let mut seen_header = false;
    // The folder of the current block, or `None` if it is deeper than `MAX_DEPTH`.
    let mut folder: Option<&str> = None;
    let mut submissions = Vec::new();

    for line in lines {
        let line = line.as_ref();
        if let Some(header) = line.strip_suffix(':').filter(|h| h.starts_with(CRAN_ROOT)) {
            seen_header = true;
            folder = (folder_depth(header) <= MAX_DEPTH).then_some(header);
            continue;
        }
        let Some(folder) = folder else { continue };
        if line.trim().is_empty() || line.starts_with("total ") {
            continue;
        }
        // Folders show up again as headers of their own blocks.
        if let ListEntry::Submission(submission) = parse_list_line(line, folder, request_time)? {
            submissions.push(submission);
        }
    }

    Ok(seen_header.then_some(submissions))
}

/// Fallback for `list_recursive`: one `LIST` per folder, down to `MAX_DEPTH`.
fn crawl_folders(ftp: &mut FtpStream, abort: &Abort) -> Result<Vec<Submission>> {
    let mut submissions = Vec::new();
    let mut folders: Vec<(u32, String)> = vec![(0, CRAN_ROOT.to_owned())];

    while let Some((depth, folder)) = folders.pop() {
        if abort.is_aborted() {
            bail!("capture aborted");
        }
        let request_time = Utc::now().round_subsecs(0);
        let lines = ftp
            .list(Some(&folder))
            .with_context(|| format!("LIST {folder} failed"))?;
        for line in lines {
            match parse_list_line(&line, &folder, request_time)? {
                ListEntry::Folder(name) if depth < MAX_DEPTH => {
                    folders.push((depth + 1, format!("{folder}/{name}")));
                }
                ListEntry::Submission(submission) => submissions.push(submission),
                ListEntry::Folder(_) | ListEntry::Other => {}
            }
        }
    }

    Ok(submissions)
}

#[derive(Debug, PartialEq)]
enum ListEntry {
    Folder(String),
    Submission(Submission),
    /// Symlinks and files that are not package tarballs.
    Other,
}

/// Parses one line of a `LIST` of `folder` (an absolute path below `CRAN_ROOT`).
fn parse_list_line(line: &str, folder: &str, request_time: DateTime<Utc>) -> Result<ListEntry> {
    let file = File::from_str(line).with_context(|| format!("unparsable LIST line {line:?}"))?;
    if file.is_directory() {
        return Ok(ListEntry::Folder(file.name().to_owned()));
    }
    if !file.is_file() {
        return Ok(ListEntry::Other);
    }
    let Some(caps) = package_file_regex().captures(file.name()) else {
        return Ok(ListEntry::Other);
    };

    // LIST times are in the server's local time (Vienna); suppaftp parses them as UTC,
    // so take the naive wall-clock time and reinterpret it.
    let wall_clock = DateTime::<Utc>::from(file.modified()).naive_utc();

    Ok(ListEntry::Submission(Submission {
        request_time,
        folder: relative_folder(folder).to_owned(),
        file_time: vienna_to_utc(wall_clock),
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

/// Converts a Vienna wall-clock time to UTC.
///
/// An ambiguous time (autumn fall-back hour) maps to its earlier instant. A time in the
/// spring-forward gap cannot exist; it is read as if the clock had not been moved forward
/// yet, i.e. shifted one hour forward into summer time.
fn vienna_to_utc(wall_clock: NaiveDateTime) -> DateTime<Utc> {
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
    use chrono::{Datelike, NaiveDate, TimeZone, Timelike};

    fn vienna(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        let naive = NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap();
        vienna_to_utc(naive)
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    #[test]
    fn vienna_winter_is_utc_plus_one() {
        assert_eq!(vienna(2024, 1, 15, 6, 2), utc(2024, 1, 15, 5, 2));
    }

    #[test]
    fn vienna_summer_is_utc_plus_two() {
        assert_eq!(vienna(2024, 7, 15, 6, 2), utc(2024, 7, 15, 4, 2));
    }

    #[test]
    fn vienna_ambiguous_hour_maps_to_earlier_instant() {
        // 2024-10-27 03:00 CEST -> 02:00 CET, so 02:30 occurs twice; the first is CEST.
        assert_eq!(vienna(2024, 10, 27, 2, 30), utc(2024, 10, 27, 0, 30));
    }

    #[test]
    fn vienna_gap_is_shifted_into_summer_time() {
        // 2024-03-31 02:00 CET -> 03:00 CEST, so 02:30 does not exist.
        assert_eq!(vienna(2024, 3, 31, 2, 30), utc(2024, 3, 31, 1, 30));
        // The instants around the gap stay in order.
        assert!(vienna(2024, 3, 31, 1, 59) < vienna(2024, 3, 31, 2, 30));
        assert!(vienna(2024, 3, 31, 2, 30) < vienna(2024, 3, 31, 3, 31));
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
                // midnight in Vienna (winter)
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
        // 06:02 Vienna winter time
        let t = sub.file_time;
        assert_eq!((t.month(), t.day(), t.hour(), t.minute()), (1, 15, 5, 2));
    }

    #[test]
    fn parses_folders_and_skips_other_files() {
        let t = Utc::now();
        let dir = "drwxr-xr-x    2 1027     1001         4096 Nov 27 06:02 pretest";
        assert_eq!(
            parse_list_line(dir, "/incoming", t).unwrap(),
            ListEntry::Folder("pretest".to_owned())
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
