//! Socket listeners, accept backoff, transport abstraction, and per-connection
//! reader/writer threads.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::state::drain_eventfd;
use super::Broker;
use crate::wire;

/// How long one `write_all` to a client may block before it is treated as slow.
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Initial sleep after a persistent-spin-risk `accept()` error.
const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
/// Upper bound on exponential backoff between consecutive `accept()` errors.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Minimum interval between repeated accept-error log lines.
const ACCEPT_LOG_RATE_LIMIT: Duration = Duration::from_secs(5);

/// Classification of an `accept()` error for server accept loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptErrorKind {
    /// Per-connection handshake hiccup (`EINTR`, `ECONNABORTED`, `ECONNRESET`,
    /// `EPROTO`): the listener is healthy, retry immediately.
    Transient,
    /// Persistent-spin-risk error (`EPERM`, `EAGAIN`/`WouldBlock`, `EMFILE`,
    /// `ENFILE`, `ENOBUFS`, `ENOMEM`): the listener may remain usable, but
    /// retrying without backoff risks a 100% CPU spin and `/run/log` flood.
    Backoff,
    /// Unrecoverable listener failure (`EBADF`, `EINVAL`, `ENOTSOCK`, etc.).
    Fatal,
}

pub(crate) fn classify_accept_error(err: &io::Error) -> AcceptErrorKind {
    use std::io::ErrorKind;
    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::OutOfMemory)
        || matches!(
            err.raw_os_error(),
            Some(
                libc::EPERM
                    | libc::EAGAIN
                    | libc::EMFILE
                    | libc::ENFILE
                    | libc::ENOBUFS
                    | libc::ENOMEM
            )
        )
    {
        return AcceptErrorKind::Backoff;
    }
    if matches!(
        err.kind(),
        ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EINTR | libc::ECONNABORTED | libc::ECONNRESET | libc::EPROTO)
    ) {
        return AcceptErrorKind::Transient;
    }
    AcceptErrorKind::Fatal
}

#[derive(Debug, Default)]
struct LogRateLimit {
    last_log: Option<Instant>,
    suppressed: u64,
}

impl LogRateLimit {
    /// Returns `Some(suppressed)` when a log line should be emitted at `now`,
    /// or `None` if this event falls inside the suppression window.
    fn check(&mut self, now: Instant, interval: Duration) -> Option<u64> {
        let should_log = match self.last_log {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= interval,
        };
        if should_log {
            self.last_log = Some(now);
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }

    fn reset(&mut self) {
        self.last_log = None;
        self.suppressed = 0;
    }
}

/// Exponential backoff and log rate-limiting state shared across `accept()`
/// loops (`broker::serve`, `broker::serve_tcp`, `bridge::serve_bridge`).
#[derive(Debug)]
pub(crate) struct AcceptBackoff {
    next_delay: Duration,
    backoff_log: LogRateLimit,
    transient_log: LogRateLimit,
}

impl Default for AcceptBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl AcceptBackoff {
    pub(crate) fn new() -> Self {
        Self {
            next_delay: ACCEPT_BACKOFF_INITIAL,
            backoff_log: LogRateLimit::default(),
            transient_log: LogRateLimit::default(),
        }
    }

    /// Reset backoff delay and consecutive persistent-error log state.
    pub(crate) fn reset(&mut self) {
        self.next_delay = ACCEPT_BACKOFF_INITIAL;
        self.backoff_log.reset();
    }

    /// Return the delay for this occurrence and double the next delay up to
    /// [`ACCEPT_BACKOFF_MAX`].
    fn next_backoff_delay(&mut self) -> Duration {
        let delay = self.next_delay;
        self.next_delay = delay.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
        delay
    }
}

/// Handle one `listener.incoming()` result:
/// - `Ok(stream)` resets backoff state and returns `Ok(Some(stream))`.
/// - Transient handshake errors (`EINTR`, `ECONNABORTED`, `ECONNRESET`,
///   `EPROTO`) reset backoff, rate-limit debug logging, and return `Ok(None)`
///   for an immediate retry.
/// - Persistent-spin-risk errors (`EPERM`, `EAGAIN`/`WouldBlock`, `EMFILE`,
///   `ENFILE`, `ENOBUFS`, `ENOMEM`) apply exponential backoff (`50ms` doubling
///   up to `2s`), rate-limit `log::warn!` (first consecutive occurrence and at
///   most once per `5s` thereafter with suppressed count), and return `Ok(None)`.
/// - All other errors (e.g., `EBADF`, `EINVAL`) are fatal and return `Err(e)`.
pub(crate) fn accept_or_backoff<T>(
    res: io::Result<T>,
    label: &str,
    backoff: &mut AcceptBackoff,
) -> io::Result<Option<T>> {
    accept_or_backoff_impl(
        res,
        label,
        backoff,
        Instant::now(),
        std::thread::sleep,
        |level, args| log::log!(level, "{args}"),
    )
}

pub(super) fn accept_or_backoff_impl<T, S, L>(
    res: io::Result<T>,
    label: &str,
    backoff: &mut AcceptBackoff,
    now: Instant,
    sleep: S,
    emit_log: L,
) -> io::Result<Option<T>>
where
    S: FnOnce(Duration),
    L: FnOnce(log::Level, std::fmt::Arguments<'_>),
{
    match res {
        Ok(stream) => {
            backoff.reset();
            Ok(Some(stream))
        }
        Err(e) => match classify_accept_error(&e) {
            AcceptErrorKind::Transient => {
                backoff.reset();
                if let Some(suppressed) = backoff.transient_log.check(now, ACCEPT_LOG_RATE_LIMIT) {
                    if suppressed == 0 {
                        emit_log(
                            log::Level::Debug,
                            format_args!("{label} transient accept error: {e}"),
                        );
                    } else {
                        emit_log(
                            log::Level::Debug,
                            format_args!(
                                "{label} transient accept error ({suppressed} suppressed): {e}"
                            ),
                        );
                    }
                }
                Ok(None)
            }
            AcceptErrorKind::Backoff => {
                let delay = backoff.next_backoff_delay();
                if let Some(suppressed) = backoff.backoff_log.check(now, ACCEPT_LOG_RATE_LIMIT) {
                    if suppressed == 0 {
                        emit_log(
                            log::Level::Warn,
                            format_args!("{label} accept error (backing off {delay:?}): {e}"),
                        );
                    } else {
                        emit_log(
                            log::Level::Warn,
                            format_args!(
                                "{label} accept error (backing off {delay:?}, {suppressed} suppressed): {e}"
                            ),
                        );
                    }
                }
                sleep(delay);
                Ok(None)
            }
            AcceptErrorKind::Fatal => Err(e),
        },
    }
}

/// Serve connections until the listener encounters a fatal error.
///
/// The caller seeds the settings capability *before* this is called and binds
/// the socket after that, so a client that can connect can never observe an
/// unseeded settings state (the settings state-ready barrier).
pub fn serve(broker: Arc<Broker>, listener: UnixListener) -> io::Result<()> {
    let mut backoff = AcceptBackoff::new();
    for stream in listener.incoming() {
        let Some(s) = accept_or_backoff(stream, "scootie-broker: Unix", &mut backoff)? else {
            continue;
        };
        let b = broker.clone();
        std::thread::spawn(move || serve_conn(b, s));
    }
    Ok(())
}

/// Serve the **cross-board bridge** (UDS↔TCP): a TCP listener whose every
/// accepted connection is one bus connection to this broker, carrying the
/// *same* Cap'n Proto envelope the Unix path carries. The peer's bridge
/// (`bridge::serve_bridge`) tunnels its local UDS clients here; local callers
/// continue using the Unix socket unchanged.
pub fn serve_tcp(broker: Arc<Broker>, listener: TcpListener) -> io::Result<()> {
    let mut backoff = AcceptBackoff::new();
    for stream in listener.incoming() {
        let Some(s) = accept_or_backoff(stream, "scootie-broker: TCP", &mut backoff)? else {
            continue;
        };
        let b = broker.clone();
        std::thread::spawn(move || serve_conn(b, s));
    }
    Ok(())
}

/// A byte stream the broker can serve the bus over. The local Unix socket and
/// the TCP bridge link share the same schema and envelope; only the underlying
/// stream type differs.
pub trait Transport: Read + Write + Send + 'static {
    fn try_clone_transport(&self) -> std::io::Result<Self>
    where
        Self: Sized;
    /// Close the socket from the writer side so a slow reader's blocked
    /// `write` is interrupted and the connection tears down.
    fn shutdown_transport(&self) -> std::io::Result<()>;
    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    /// Non-blocking check for peer hangup/error so a connection parked in a
    /// blocking wait (`QueueReceive`/`RpcCall` with `deadline_ms == 0`) still
    /// notices a dead peer and releases its threads.
    fn peer_closed(&self) -> bool;
    /// Underlying socket file descriptor for `poll(2)` readiness/hangup waits.
    fn raw_fd(&self) -> RawFd;
}

fn poll_peer_closed(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLRDHUP,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0
        && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP | libc::POLLNVAL)) != 0
}

impl Transport for UnixStream {
    fn try_clone_transport(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_transport(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }

    fn peer_closed(&self) -> bool {
        poll_peer_closed(self.as_raw_fd())
    }

    fn raw_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

impl Transport for std::net::TcpStream {
    fn try_clone_transport(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_transport(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }

    fn peer_closed(&self) -> bool {
        poll_peer_closed(self.as_raw_fd())
    }

    fn raw_fd(&self) -> RawFd {
        self.as_raw_fd()
    }
}

/// Bind a Unix socket.
///
/// A socket file left behind by a crashed broker is replaced. A socket file that
/// still **answers** belongs to a live broker and is never stolen: silently
/// unlinking it would hijack another process's bus (two runs sharing one socket
/// path made the harness corpus flaky). The caller gets `AddrInUse` instead, so
/// a collision is loud, not a wrong-broker pass.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("{} is already served by a live broker", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

/// Serve one bus connection over any transport. The read side drives
/// `dispatch`; a writer thread drains the connection's outbound queue in
/// batches and blocks indefinitely in `poll(2)` on `[socket_fd(POLLRDHUP),
/// wake_fd(POLLIN)]` when idle (0 idle wakeups/sec).
pub(super) fn serve_conn<S: Transport>(broker: Arc<Broker>, stream: S) {
    let (conn, rx) = broker.connect();
    let write_stream = match stream.try_clone_transport() {
        Ok(s) => s,
        Err(_) => {
            broker.disconnect(conn);
            return;
        }
    };
    let _ = write_stream.set_write_timeout_transport(Some(WRITE_TIMEOUT));
    let writer_broker = broker.clone();
    let writer = std::thread::spawn(move || {
        let socket_fd = write_stream.raw_fd();
        let wake_fd = rx.state.wake_raw_fd();
        let mut w = BufWriter::new(write_stream);
        loop {
            let (batch, closed) = {
                let mut g = rx.state.inner.lock();
                if g.overflowed {
                    break;
                }
                let batch = std::mem::take(&mut g.queue);
                g.pending_bytes = 0;
                let closed = g.closed;
                if batch.is_empty() && !closed {
                    drain_eventfd(wake_fd);
                }
                (batch, closed)
            };
            if !batch.is_empty() {
                let mut ok = true;
                for bytes in batch {
                    if w.write_all(&bytes).is_err() {
                        ok = false;
                        break;
                    }
                }
                if !ok || w.flush().is_err() {
                    break;
                }
                if closed {
                    break;
                }
                continue;
            }
            if closed {
                break;
            }
            let mut pfds = [
                libc::pollfd {
                    fd: socket_fd,
                    events: libc::POLLRDHUP,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` is a valid 2-element `pollfd` array.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if (pfds[0].revents
                & (libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP | libc::POLLNVAL))
                != 0
            {
                break;
            }
        }
        // Unblock both a blocked reader and any in-flight blocking dispatch
        // (e.g. QueueReceive / RpcCall with deadline_ms == 0).
        writer_broker.disconnect(conn);
        // Unblock the reader side on the same socket: without this a client
        // that stopped reading would keep the connection open forever.
        let _ = w.get_ref().shutdown_transport();
    });
    let mut r = BufReader::new(stream);
    while let Ok(Some(msg)) = wire::read(&mut r) {
        broker.dispatch(conn, &msg);
    }
    broker.disconnect(conn);
    let _ = writer.join();
}
