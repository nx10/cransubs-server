//! Blocking FTP sessions with CRAN, bounded by timeouts and abortable from other threads.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime};
use std::{
    fmt, io,
    net::{Shutdown, SocketAddr, TcpStream},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use suppaftp::{FtpError, FtpStream, Status};

const CRAN_HOST: &str = "cran.r-project.org:21";
const CRAN_USER: &str = "anonymous";
const CRAN_PASSWORD: &str = "anonymous";

/// Timeout for the DNS lookup and for each TCP connect (control and data connections).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an aborted session's blocking thread is waited for. Once aborted it cannot make
/// further requests to CRAN, so after this it is left to finish on its own (it may still sit
/// in a `connect_timeout` for up to `CONNECT_TIMEOUT`).
pub const ABORT_GRACE: Duration = Duration::from_secs(1);
/// Read/write timeout on every socket: a server that stops sending fails the session.
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `work` in a logged-in FTP session with CRAN on a blocking thread.
///
/// After `deadline` the session is aborted, and the returned future completes within
/// `CONNECT_TIMEOUT` (DNS) + `deadline` + `ABORT_GRACE`. `abort` can also be triggered from
/// elsewhere, e.g. on shutdown, and dropping the returned future aborts the session too.
/// `hold` is dropped only when the blocking thread ends, even if this future completes or is
/// dropped earlier (e.g. to keep a semaphore permit).
pub async fn session<T, F, H>(abort: Abort, deadline: Duration, hold: H, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut FtpStream) -> Result<T> + Send + 'static,
    H: Send + 'static,
{
    let mut guard = AbortOnDrop {
        abort: abort.clone(),
        armed: true,
    };
    let started = Instant::now();
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host(CRAN_HOST))
            .await
            .context("DNS lookup timed out")?
            .map_err(DnsFailed)?
            .collect();

    let mut task = tokio::task::spawn_blocking({
        let abort = abort.clone();
        move || {
            let _hold = hold;
            let mut ftp = connect(&addrs, &abort)?;
            ftp.login(CRAN_USER, CRAN_PASSWORD)?;
            let result = work(&mut ftp);
            let _ = ftp.quit();
            result
        }
    });

    let result = match tokio::time::timeout(deadline, &mut task).await {
        Ok(joined) => joined
            .context("FTP task panicked")
            .and_then(|result| result),
        Err(_) => {
            abort.abort();
            // Shutting down the sockets unblocks the thread promptly, unless it is connecting.
            let _ = tokio::time::timeout(ABORT_GRACE, task).await;
            Err(DeadlineExceeded(deadline).into())
        }
    };
    guard.armed = false;
    tracing::debug!(
        duration_ms = started.elapsed().as_millis(),
        ok = result.is_ok(),
        "FTP session finished"
    );
    result
}

/// A failed DNS lookup of the FTP server.
#[derive(Debug)]
pub struct DnsFailed(io::Error);

impl fmt::Display for DnsFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DNS lookup failed")
    }
}

impl std::error::Error for DnsFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// The error of a session that ran past its deadline.
#[derive(Debug)]
pub struct DeadlineExceeded(Duration);

impl fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FTP session exceeded the deadline of {:?}", self.0)
    }
}

impl std::error::Error for DeadlineExceeded {}

/// Aborts the session if `session` is dropped before the blocking work has finished.
struct AbortOnDrop {
    abort: Abort,
    armed: bool,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.abort.abort();
        }
    }
}

/// The modification time of `path`, as CRAN's server reports it (UTC+1, see
/// `snapshot::ftp_time_to_utc`).
/// `None` if the file does not exist (anymore): CRAN often moves tarballs between folders.
pub async fn mdtm(
    path: String,
    deadline: Duration,
    hold: impl Send + 'static,
) -> Result<Option<NaiveDateTime>> {
    session(Abort::default(), deadline, hold, move |ftp| {
        let t = match ftp.mdtm(&path) {
            Ok(t) => t,
            Err(FtpError::UnexpectedResponse(response))
                if response.status == Status::FileUnavailable =>
            {
                tracing::debug!(code = response.status.code(), "MDTM: file unavailable");
                return Ok(None);
            }
            Err(err) => return Err(err).context("MDTM failed"),
        };
        NaiveDate::from_ymd_opt(t.year().into(), t.month().try_into()?, t.day().try_into()?)
            .and_then(|d| {
                d.and_hms_opt(
                    t.hour().try_into().ok()?,
                    t.minute().try_into().ok()?,
                    t.second().try_into().ok()?,
                )
            })
            .map(Some)
            .context("MDTM returned an invalid time")
    })
    .await
}

/// The bare names (without directory) that `NLST path` returns.
pub async fn nlst(path: String, abort: Abort, deadline: Duration) -> Result<Vec<String>> {
    session(abort, deadline, (), move |ftp| {
        let lines = ftp
            .nlst(Some(&path))
            .with_context(|| format!("NLST {path} failed"))?;
        Ok(lines
            .iter()
            .filter_map(|line| nlst_name(line))
            .map(str::to_owned)
            .collect())
    })
    .await
}

/// The bare name in an `NLST` line, which may be a path and may end with `/`.
fn nlst_name(line: &str) -> Option<&str> {
    let name = line.trim().trim_end_matches('/').rsplit('/').next()?;
    (!name.is_empty() && name != "." && name != "..").then_some(name)
}

/// Lets another thread stop a running session by shutting down its sockets, which makes any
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
            return Err(io::Error::other("FTP session aborted"));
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
    if abort.is_aborted() {
        return Err(io::Error::other("FTP session aborted"));
    }
    let socket = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    socket.set_read_timeout(Some(IO_TIMEOUT))?;
    socket.set_write_timeout(Some(IO_TIMEOUT))?;
    abort.track(&socket, kind)?;
    Ok(socket)
}

/// Connects to the first address that accepts the connection and sends a valid greeting.
fn connect(addrs: &[SocketAddr], abort: &Abort) -> Result<FtpStream> {
    let mut last_error = None;
    for &addr in addrs {
        let result = open_connection(addr, abort, Connection::Control)
            .map_err(anyhow::Error::from)
            .and_then(|socket| Ok(FtpStream::connect_with_stream(socket)?));
        match result {
            Ok(ftp) => {
                let data_abort = abort.clone();
                return Ok(ftp.passive_stream_builder(move |addr| {
                    open_connection(addr, &data_abort, Connection::Data)
                        .map_err(FtpError::ConnectionError)
                }));
            }
            // Another address will not help after an abort.
            Err(err) if abort.is_aborted() => return Err(err),
            Err(err) => {
                tracing::debug!("FTP connect to {addr} failed: {err:#}");
                last_error = Some(err);
            }
        }
    }
    match last_error {
        Some(err) => Err(err.context(format!("could not connect to {CRAN_HOST}"))),
        None => bail!("{CRAN_HOST} did not resolve to any address"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nlst_names_are_bare() {
        assert_eq!(nlst_name("A3"), Some("A3"));
        assert_eq!(nlst_name("  dlm.ext\r"), Some("dlm.ext"));
        assert_eq!(nlst_name("/pub/R/src/contrib/Archive/A3"), Some("A3"));
        assert_eq!(nlst_name("/pub/R/src/contrib/Archive/A3/"), Some("A3"));
        assert_eq!(nlst_name("A3/"), Some("A3"));
        assert_eq!(nlst_name("."), None);
        assert_eq!(nlst_name(".."), None);
        assert_eq!(nlst_name(""), None);
        assert_eq!(nlst_name("/"), None);
    }

    #[test]
    fn dropping_a_session_aborts_it() {
        let abort = Abort::default();
        drop(AbortOnDrop {
            abort: abort.clone(),
            armed: true,
        });
        assert!(abort.is_aborted());
        let abort = Abort::default();
        drop(AbortOnDrop {
            abort: abort.clone(),
            armed: false,
        });
        assert!(!abort.is_aborted());
    }
}
