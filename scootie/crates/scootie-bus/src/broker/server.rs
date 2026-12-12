//! Single-thread Linux `epoll` broker reactor, listener bind helper, and
//! accept-error backoff / log rate-limiting.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::state::{ConnId, OutboundState, ReactorWake};
use super::Broker;
use crate::sys::{drain_eventfd, StopHandle};
use crate::wire;

/// Maximum concurrent client connections accepted by one reactor.
pub const MAX_CONNECTIONS: usize = 128;

/// Maximum events pulled per `epoll_wait(2)` syscall.
const MAX_EVENTS: usize = 64;
/// Temporary stack buffer for each non-blocking `read(2)`.
const READ_CHUNK: usize = 16 * 1024;
/// Cap inbound bytes read per connection per reactor turn so one busy client
/// cannot starve other connections.
const MAX_READ_PER_TURN: usize = 256 * 1024;
/// Coalesce outbound frames up to this size before issuing `write(2)`.
const WRITE_BATCH_TARGET: usize = 64 * 1024;
/// Hard ceiling on buffered inbound bytes matching `connection::frame_size`.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Initial backoff after a persistent-spin-risk `accept()` error.
const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
/// Upper bound on exponential backoff between consecutive `accept()` errors.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Minimum interval between repeated accept-error or connection-cap warnings.
const ACCEPT_LOG_RATE_LIMIT: Duration = Duration::from_secs(5);

const TOKEN_STOP: u64 = 0;
const TOKEN_WAKE: u64 = 1;
const TOKEN_UNIX_LISTENER: u64 = 2;
const TOKEN_TCP_LISTENER: u64 = 3;
const TOKEN_CONN_BASE: u64 = 4;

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
pub(crate) struct LogRateLimit {
    last_log: Option<Instant>,
    suppressed: u64,
}

impl LogRateLimit {
    /// Returns `Some(suppressed)` when a log line should be emitted at `now`,
    /// or `None` if this event falls inside the suppression window.
    pub(crate) fn check(&mut self, now: Instant, interval: Duration) -> Option<u64> {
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

    pub(crate) fn reset(&mut self) {
        self.last_log = None;
        self.suppressed = 0;
    }
}

/// Exponential backoff and log rate-limiting state shared across `accept()`
/// loops (`broker::serve_listeners`, `bridge::serve_bridge_until`).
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
    pub(crate) fn next_backoff_delay(&mut self) -> Duration {
        let delay = self.next_delay;
        self.next_delay = delay.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
        delay
    }

    /// Log a rate-limited transient accept error.
    pub(crate) fn log_transient(&mut self, label: &str, err: &io::Error) {
        self.reset();
        if let Some(suppressed) = self
            .transient_log
            .check(Instant::now(), ACCEPT_LOG_RATE_LIMIT)
        {
            if suppressed == 0 {
                log::debug!("{label} transient accept error: {err}");
            } else {
                log::debug!("{label} transient accept error ({suppressed} suppressed): {err}");
            }
        }
    }

    /// Compute the next backoff delay and log a rate-limited warning.
    pub(crate) fn record_backoff(&mut self, label: &str, err: &io::Error) -> Duration {
        let delay = self.next_backoff_delay();
        if let Some(suppressed) = self
            .backoff_log
            .check(Instant::now(), ACCEPT_LOG_RATE_LIMIT)
        {
            if suppressed == 0 {
                log::warn!("{label} accept error (backing off {delay:?}): {err}");
            } else {
                log::warn!(
                    "{label} accept error (backing off {delay:?}, {suppressed} suppressed): {err}"
                );
            }
        }
        delay
    }
}

#[cfg(test)]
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

#[cfg(test)]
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

/// Bind a Unix socket.
///
/// A socket file left behind by a crashed broker is replaced. A socket file that
/// still **answers** belongs to a live broker and is never stolen: silently
/// unlinking it would hijack another process's bus. The caller gets `AddrInUse`
/// instead.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{} is already served by a live broker", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

/// Serve a Unix socket listener until `stop` is signaled or the listener
/// encounters a fatal error.
pub fn serve_until(
    broker: Arc<Broker>,
    listener: UnixListener,
    stop: StopHandle,
) -> io::Result<()> {
    serve_listeners(broker, Some(listener), None, stop)
}

/// Serve a TCP bridge listener until `stop` is signaled or the listener
/// encounters a fatal error.
pub fn serve_tcp_until(
    broker: Arc<Broker>,
    listener: TcpListener,
    stop: StopHandle,
) -> io::Result<()> {
    serve_listeners(broker, None, Some(listener), stop)
}

/// Serve connections on `listener` until a fatal listener error occurs.
///
/// The caller seeds the settings capability *before* this is called and binds
/// the socket after that, so a client that can connect can never observe an
/// unseeded settings state (the settings state-ready barrier).
pub fn serve(broker: Arc<Broker>, listener: UnixListener) -> io::Result<()> {
    serve_until(broker, listener, StopHandle::new()?)
}

/// Serve the **cross-board bridge** (UDS↔TCP) until a fatal listener error occurs.
pub fn serve_tcp(broker: Arc<Broker>, listener: TcpListener) -> io::Result<()> {
    serve_tcp_until(broker, listener, StopHandle::new()?)
}

/// Minimal safe wrapper around a Linux `epoll` instance (`EPOLL_CLOEXEC`).
struct Epoll {
    fd: OwnedFd,
}

impl Epoll {
    fn new() -> io::Result<Self> {
        // SAFETY: valid flag for epoll_create1(2).
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: newly created valid epoll descriptor.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn add(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epoll fd and initialized epoll_event pointer.
        let rc = unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn modify(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epoll fd and initialized epoll_event pointer.
        let rc = unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), libc::EPOLL_CTL_MOD, fd, &mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn delete(&self, fd: RawFd) {
        // SAFETY: valid epoll fd; deleting before closing fd ignores ENOENT/EBADF.
        unsafe {
            let _ = libc::epoll_ctl(
                self.fd.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                std::ptr::null_mut(),
            );
        }
    }

    fn wait(&self, events: &mut [libc::epoll_event], timeout_ms: i32) -> io::Result<usize> {
        // SAFETY: `events` is a valid writable slice of `epoll_event`.
        let rc = unsafe {
            libc::epoll_wait(
                self.fd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as i32,
                timeout_ms,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
}

enum PeerSocket {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl PeerSocket {
    fn raw_fd(&self) -> RawFd {
        match self {
            Self::Unix(s) => s.as_raw_fd(),
            Self::Tcp(s) => s.as_raw_fd(),
        }
    }

    fn read_nb(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }

    fn write_nb(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }
}

struct ConnIo {
    conn_id: ConnId,
    socket: PeerSocket,
    outbound: Arc<OutboundState>,
    read_buf: Vec<u8>,
    read_off: usize,
    write_buf: Vec<u8>,
    write_off: usize,
    epollout_armed: bool,
}

impl ConnIo {
    fn new(conn_id: ConnId, socket: PeerSocket, outbound: Arc<OutboundState>) -> Self {
        Self {
            conn_id,
            socket,
            outbound,
            read_buf: Vec::new(),
            read_off: 0,
            write_buf: Vec::new(),
            write_off: 0,
            epollout_armed: false,
        }
    }

    fn token(&self) -> u64 {
        TOKEN_CONN_BASE + self.conn_id
    }

    fn compact_read_buf(&mut self) {
        if self.read_off == self.read_buf.len() {
            self.read_buf.clear();
            self.read_off = 0;
            if self.read_buf.capacity() > 256 * 1024 {
                self.read_buf.shrink_to(16 * 1024);
            }
        } else if self.read_off >= 16 * 1024 {
            self.read_buf.drain(..self.read_off);
            self.read_off = 0;
        }
    }
}

struct ListenerSlot<L> {
    listener: L,
    token: u64,
    label: &'static str,
    backoff: AcceptBackoff,
    paused_until: Option<Instant>,
    armed: bool,
}

impl<L: AsRawFd> ListenerSlot<L> {
    fn new(listener: L, token: u64, label: &'static str, epoll: &Epoll) -> io::Result<Self> {
        epoll.add(listener.as_raw_fd(), libc::EPOLLIN as u32, token)?;
        Ok(Self {
            listener,
            token,
            label,
            backoff: AcceptBackoff::new(),
            paused_until: None,
            armed: true,
        })
    }

    fn pause(&mut self, epoll: &Epoll, until: Instant) {
        if self.armed {
            epoll.delete(self.listener.as_raw_fd());
            self.armed = false;
        }
        self.paused_until = Some(until);
    }

    fn maybe_rearm(&mut self, epoll: &Epoll, now: Instant) -> io::Result<()> {
        if let Some(until) = self.paused_until {
            if now >= until {
                self.paused_until = None;
                if !self.armed {
                    epoll.add(self.listener.as_raw_fd(), libc::EPOLLIN as u32, self.token)?;
                    self.armed = true;
                }
            }
        }
        Ok(())
    }
}

fn min_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Single-thread Linux `epoll` reactor serving an optional Unix listener and
/// optional TCP listener on one event loop with:
/// - `MAX_CONNECTIONS` (128) connection cap,
/// - `TCP_NODELAY` on every accepted TCP socket,
/// - 0 Hz idle wakeups (dynamic `epoll_wait` timeout from active TTL/queue/RPC deadlines),
/// - proactive `StateKey` expiry notifications,
/// - immediate clean shutdown via `StopHandle`.
pub fn serve_listeners(
    broker: Arc<Broker>,
    unix_listener: Option<UnixListener>,
    tcp_listener: Option<TcpListener>,
    stop: StopHandle,
) -> io::Result<()> {
    let epoll = Epoll::new()?;
    let wake = ReactorWake::new()?;

    epoll.add(stop.raw_fd(), libc::EPOLLIN as u32, TOKEN_STOP)?;
    epoll.add(wake.raw_fd(), libc::EPOLLIN as u32, TOKEN_WAKE)?;

    let mut unix_slot = match unix_listener {
        Some(l) => {
            l.set_nonblocking(true)?;
            Some(ListenerSlot::new(
                l,
                TOKEN_UNIX_LISTENER,
                "scootie-broker: Unix",
                &epoll,
            )?)
        }
        None => None,
    };

    let mut tcp_slot = match tcp_listener {
        Some(l) => {
            l.set_nonblocking(true)?;
            Some(ListenerSlot::new(
                l,
                TOKEN_TCP_LISTENER,
                "scootie-broker: TCP",
                &epoll,
            )?)
        }
        None => None,
    };

    let mut conns: HashMap<ConnId, ConnIo> = HashMap::new();
    let mut cap_log = LogRateLimit::default();
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_EVENTS];

    let result = loop {
        if stop.is_stopped() {
            break Ok(());
        }

        let now = Instant::now();
        if let Some(slot) = unix_slot.as_mut() {
            if let Err(e) = slot.maybe_rearm(&epoll, now) {
                break Err(e);
            }
        }
        if let Some(slot) = tcp_slot.as_mut() {
            if let Err(e) = slot.maybe_rearm(&epoll, now) {
                break Err(e);
            }
        }

        let next_broker_timer = broker.sweep_timers();
        flush_dirty(&epoll, &mut conns, &wake, &broker);

        let next_pause = min_instant(
            unix_slot.as_ref().and_then(|s| s.paused_until),
            tcp_slot.as_ref().and_then(|s| s.paused_until),
        );
        let next_wake = min_instant(next_broker_timer, next_pause);
        let timeout_ms: i32 = match next_wake {
            None => -1,
            Some(at) => {
                let now = Instant::now();
                if at <= now {
                    0
                } else {
                    let ms = at.duration_since(now).as_millis();
                    let rounded = if ms == 0 { 1 } else { ms };
                    rounded.min(i32::MAX as u128) as i32
                }
            }
        };

        let n = match epoll.wait(&mut events, timeout_ms) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        };

        for ev in &events[..n] {
            let token = ev.u64;
            let mask = ev.events;
            match token {
                TOKEN_STOP => {
                    drain_eventfd(stop.raw_fd());
                    stop.stop();
                    break;
                }
                TOKEN_WAKE => {
                    flush_dirty(&epoll, &mut conns, &wake, &broker);
                }
                TOKEN_UNIX_LISTENER => {
                    if let Some(slot) = unix_slot.as_mut() {
                        if let Err(e) = accept_unix_batch(
                            slot,
                            &epoll,
                            &broker,
                            &wake,
                            &mut conns,
                            &mut cap_log,
                        ) {
                            cleanup_all(&epoll, &mut conns, &broker);
                            return Err(e);
                        }
                    }
                }
                TOKEN_TCP_LISTENER => {
                    if let Some(slot) = tcp_slot.as_mut() {
                        if let Err(e) =
                            accept_tcp_batch(slot, &epoll, &broker, &wake, &mut conns, &mut cap_log)
                        {
                            cleanup_all(&epoll, &mut conns, &broker);
                            return Err(e);
                        }
                    }
                }
                t if t >= TOKEN_CONN_BASE => {
                    let conn_id = t - TOKEN_CONN_BASE;
                    let mut should_close = false;
                    let mut more_buffered = false;

                    if (mask & (libc::EPOLLIN as u32)) != 0 {
                        match handle_readable(&epoll, &mut conns, conn_id, &broker) {
                            ReadOutcome::Ok => {}
                            ReadOutcome::MoreBuffered => more_buffered = true,
                            ReadOutcome::Close => should_close = true,
                        }
                    }

                    if !should_close
                        && (mask & (libc::EPOLLOUT as u32)) != 0
                        && !flush_conn(&epoll, &mut conns, conn_id)
                    {
                        should_close = true;
                    }

                    if !should_close
                        && ((mask & (libc::EPOLLERR as u32)) != 0
                            || (!more_buffered
                                && (mask & ((libc::EPOLLHUP | libc::EPOLLRDHUP) as u32)) != 0))
                    {
                        should_close = true;
                    }

                    if should_close {
                        teardown_conn(&epoll, &mut conns, conn_id, &broker);
                    }

                    // Flush any outbound replies/notifications generated by dispatch or disconnect.
                    flush_dirty(&epoll, &mut conns, &wake, &broker);
                }
                _ => {}
            }
        }
    };

    cleanup_all(&epoll, &mut conns, &broker);
    result
}

fn accept_unix_batch(
    slot: &mut ListenerSlot<UnixListener>,
    epoll: &Epoll,
    broker: &Broker,
    wake: &Arc<ReactorWake>,
    conns: &mut HashMap<ConnId, ConnIo>,
    cap_log: &mut LogRateLimit,
) -> io::Result<()> {
    loop {
        match slot.listener.accept() {
            Ok((stream, _)) => {
                slot.backoff.reset();
                if conns.len() >= MAX_CONNECTIONS {
                    log_conn_cap(cap_log);
                    drop(stream);
                    continue;
                }
                if let Err(e) = stream.set_nonblocking(true) {
                    log::debug!("scootie-broker: Unix set_nonblocking failed: {e}");
                    continue;
                }
                register_conn(epoll, broker, wake, conns, PeerSocket::Unix(stream));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => match classify_accept_error(&e) {
                AcceptErrorKind::Transient => slot.backoff.log_transient(slot.label, &e),
                AcceptErrorKind::Backoff => {
                    let delay = slot.backoff.record_backoff(slot.label, &e);
                    slot.pause(epoll, Instant::now() + delay);
                    return Ok(());
                }
                AcceptErrorKind::Fatal => return Err(e),
            },
        }
    }
}

fn accept_tcp_batch(
    slot: &mut ListenerSlot<TcpListener>,
    epoll: &Epoll,
    broker: &Broker,
    wake: &Arc<ReactorWake>,
    conns: &mut HashMap<ConnId, ConnIo>,
    cap_log: &mut LogRateLimit,
) -> io::Result<()> {
    loop {
        match slot.listener.accept() {
            Ok((stream, _)) => {
                slot.backoff.reset();
                if conns.len() >= MAX_CONNECTIONS {
                    log_conn_cap(cap_log);
                    drop(stream);
                    continue;
                }
                let _ = stream.set_nodelay(true);
                if let Err(e) = stream.set_nonblocking(true) {
                    log::debug!("scootie-broker: TCP set_nonblocking failed: {e}");
                    continue;
                }
                register_conn(epoll, broker, wake, conns, PeerSocket::Tcp(stream));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => match classify_accept_error(&e) {
                AcceptErrorKind::Transient => slot.backoff.log_transient(slot.label, &e),
                AcceptErrorKind::Backoff => {
                    let delay = slot.backoff.record_backoff(slot.label, &e);
                    slot.pause(epoll, Instant::now() + delay);
                    return Ok(());
                }
                AcceptErrorKind::Fatal => return Err(e),
            },
        }
    }
}

fn log_conn_cap(cap_log: &mut LogRateLimit) {
    if let Some(suppressed) = cap_log.check(Instant::now(), ACCEPT_LOG_RATE_LIMIT) {
        if suppressed == 0 {
            log::warn!(
                "scootie-broker: max connections ({MAX_CONNECTIONS}) reached; rejecting excess client"
            );
        } else {
            log::warn!(
                "scootie-broker: max connections ({MAX_CONNECTIONS}) reached; rejecting excess client ({suppressed} suppressed)"
            );
        }
    }
}

fn register_conn(
    epoll: &Epoll,
    broker: &Broker,
    wake: &Arc<ReactorWake>,
    conns: &mut HashMap<ConnId, ConnIo>,
    socket: PeerSocket,
) {
    let Ok((conn_id, outbound)) = broker.connect_with_wake(Some(Arc::clone(wake))) else {
        return;
    };
    let fd = socket.raw_fd();
    let token = TOKEN_CONN_BASE + conn_id;
    let events = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
    if let Err(e) = epoll.add(fd, events, token) {
        log::warn!("scootie-broker: epoll_ctl ADD conn {conn_id} failed: {e}");
        broker.disconnect(conn_id);
        return;
    }
    conns.insert(conn_id, ConnIo::new(conn_id, socket, outbound));
}

enum ReadOutcome {
    Ok,
    MoreBuffered,
    Close,
}

/// Read available bytes and dispatch every complete Cap'n Proto frame.
fn handle_readable(
    epoll: &Epoll,
    conns: &mut HashMap<ConnId, ConnIo>,
    conn_id: ConnId,
    broker: &Broker,
) -> ReadOutcome {
    let mut frames = Vec::new();
    let mut eof = false;
    let mut hit_cap = false;

    {
        let Some(io) = conns.get_mut(&conn_id) else {
            return ReadOutcome::Close;
        };
        let mut total_read = 0usize;
        let mut chunk = [0u8; READ_CHUNK];
        while total_read < MAX_READ_PER_TURN {
            match io.socket.read_nb(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    io.read_buf.extend_from_slice(&chunk[..n]);
                    total_read += n;
                    if io.read_buf.len().saturating_sub(io.read_off) > MAX_FRAME_BYTES {
                        return ReadOutcome::Close;
                    }
                    if n < chunk.len() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return ReadOutcome::Close,
            }
        }
        if !eof && total_read >= MAX_READ_PER_TURN {
            hit_cap = true;
        }

        loop {
            let unread = &io.read_buf[io.read_off..];
            match crate::connection::frame_size(unread) {
                Ok(Some(size)) if unread.len() >= size => match wire::read(&unread[..size]) {
                    Ok(Some(msg)) => {
                        io.read_off += size;
                        frames.push(msg);
                    }
                    Ok(None) | Err(_) => return ReadOutcome::Close,
                },
                Ok(_) => break,
                Err(_) => return ReadOutcome::Close,
            }
        }
        io.compact_read_buf();
    }

    for msg in frames {
        broker.dispatch(conn_id, &msg);
    }

    if eof {
        // Best-effort flush of any replies produced before closing the peer.
        let _ = flush_conn(epoll, conns, conn_id);
        return ReadOutcome::Close;
    }
    if hit_cap {
        ReadOutcome::MoreBuffered
    } else {
        ReadOutcome::Ok
    }
}

/// Drain outbound queue into the non-blocking socket for `conn_id`, toggling
/// `EPOLLOUT` only while unsent bytes remain. Returns `false` if the connection
/// should be torn down (slow-client overflow, write error, or closed).
fn flush_conn(epoll: &Epoll, conns: &mut HashMap<ConnId, ConnIo>, conn_id: ConnId) -> bool {
    let Some(io) = conns.get_mut(&conn_id) else {
        return true;
    };

    loop {
        let mut closed = false;
        if io.write_off == io.write_buf.len() {
            io.write_buf.clear();
            io.write_off = 0;
            let mut g = io.outbound.inner.lock();
            if g.overflowed {
                return false;
            }
            while io.write_buf.len() < WRITE_BATCH_TARGET {
                let Some(frame) = g.queue.pop_front() else {
                    break;
                };
                g.pending_bytes = g.pending_bytes.saturating_sub(frame.len());
                io.write_buf.extend_from_slice(&frame);
            }
            closed = g.closed && g.queue.is_empty();
        } else if io.outbound.inner.lock().overflowed {
            return false;
        }

        if io.write_off == io.write_buf.len() {
            if io.write_buf.capacity() > 256 * 1024 {
                io.write_buf.shrink_to(16 * 1024);
            }
            if closed {
                return false;
            }
            if io.epollout_armed {
                let events = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
                if epoll
                    .modify(io.socket.raw_fd(), events, io.token())
                    .is_err()
                {
                    return false;
                }
                io.epollout_armed = false;
            }
            return true;
        }

        match io.socket.write_nb(&io.write_buf[io.write_off..]) {
            Ok(0) => return false,
            Ok(n) => {
                io.write_off += n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if !io.epollout_armed {
                    let events = (libc::EPOLLIN | libc::EPOLLOUT | libc::EPOLLRDHUP) as u32;
                    if epoll
                        .modify(io.socket.raw_fd(), events, io.token())
                        .is_err()
                    {
                        return false;
                    }
                    io.epollout_armed = true;
                }
                return true;
            }
            Err(_) => return false,
        }
    }
}

fn flush_dirty(
    epoll: &Epoll,
    conns: &mut HashMap<ConnId, ConnIo>,
    wake: &ReactorWake,
    broker: &Broker,
) {
    loop {
        let dirty = wake.take_dirty();
        if dirty.is_empty() {
            break;
        }
        let mut to_close = Vec::new();
        for conn_id in dirty {
            if conns.contains_key(&conn_id) && !flush_conn(epoll, conns, conn_id) {
                to_close.push(conn_id);
            }
        }
        for conn_id in to_close {
            teardown_conn(epoll, conns, conn_id, broker);
        }
    }
}

fn teardown_conn(
    epoll: &Epoll,
    conns: &mut HashMap<ConnId, ConnIo>,
    conn_id: ConnId,
    broker: &Broker,
) {
    if let Some(io) = conns.remove(&conn_id) {
        epoll.delete(io.socket.raw_fd());
        drop(io);
    }
    broker.disconnect(conn_id);
}

fn cleanup_all(epoll: &Epoll, conns: &mut HashMap<ConnId, ConnIo>, broker: &Broker) {
    let ids: Vec<ConnId> = conns.keys().copied().collect();
    for id in ids {
        teardown_conn(epoll, conns, id, broker);
    }
}
