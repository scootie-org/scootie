//! The **cross-board bus bridge** (single-thread `epoll` UDS↔TCP raw byte relay).
//!
//! Each board exposes a local Unix socket (`/run/scootie/bus.sock`), and across
//! `usb0` (or the PPP fallback) a **broker-to-broker link carries the same
//! schema**. Only one board owns the datastore state; the other board serves
//! its local `/run/scootie/bus.sock` and *bridges* every local client's raw
//! byte stream over TCP to the owning broker without parsing or re-encoding
//! Cap'n Proto frames.
//!
//! Shape:
//! - One single-thread `epoll` loop owns the Unix listener, all accepted client
//!   pairs (capped at [`crate::broker::MAX_CONNECTIONS`]), non-blocking
//!   `TCP_NODELAY` outbound connects, and fixed-capacity 16 KiB ring buffers in
//!   each direction with `EPOLLIN`/`EPOLLOUT` backpressure.
//! - One event-driven `monitor_peer` thread sleeps on a condvar with zero
//!   probes while the peer is healthy, and probes with exponential backoff
//!   (50 ms → 2 s) only while down.
//! - Clean immediate shutdown via [`StopHandle`].

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::broker::{
    classify_accept_error, AcceptBackoff, AcceptErrorKind, LogRateLimit, MAX_CONNECTIONS,
};
use crate::sys::{drain_eventfd, Epoll, StopHandle};

/// Per-attempt TCP connect timeout for background peer monitor probes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// First retry delay for `monitor_peer`, doubling up to [`BACKOFF_MAX`].
const BACKOFF_START: Duration = Duration::from_millis(50);
const BACKOFF_MAX: Duration = Duration::from_millis(2000);
/// Whole budget for a local client's non-blocking dial attempt.
const CLIENT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1000);
/// Minimum interval between repeated connection-cap warnings.
const CAP_LOG_RATE_LIMIT: Duration = Duration::from_secs(5);
/// Fixed per-direction ring buffer size (zero per-frame heap allocations).
const RING_CAPACITY: usize = 16 * 1024;
const MAX_EVENTS: usize = 64;

const TOKEN_STOP: u64 = 0;
const TOKEN_LISTENER: u64 = 1;

fn local_token(pair_id: u64) -> u64 {
    pair_id << 1
}

fn remote_token(pair_id: u64) -> u64 {
    (pair_id << 1) | 1
}

struct PeerHealthState {
    up: bool,
    logged_once: bool,
    shutdown: bool,
    addrs: Vec<SocketAddr>,
}

/// Event-driven liveness state shared between the bridge reactor and `monitor_peer`.
struct PeerHealth {
    peer: String,
    state: Mutex<PeerHealthState>,
    cvar: Condvar,
}

impl PeerHealth {
    fn new(peer: impl Into<String>) -> Self {
        let peer = peer.into();
        let addrs = peer.parse::<SocketAddr>().ok().into_iter().collect();
        Self {
            peer,
            state: Mutex::new(PeerHealthState {
                up: false,
                logged_once: false,
                shutdown: false,
                addrs,
            }),
            cvar: Condvar::new(),
        }
    }

    fn cached_addrs(&self) -> Vec<SocketAddr> {
        self.state.lock().addrs.clone()
    }

    fn set_addrs(&self, addrs: Vec<SocketAddr>) {
        self.state.lock().addrs = addrs;
    }

    #[cfg(test)]
    fn is_up(&self) -> bool {
        self.state.lock().up
    }

    /// Record that the peer answered. Logs `peer up` on `false -> true` (or
    /// first observation) and wakes `monitor_peer` if it was sleeping in retry
    /// backoff.
    fn mark_up(&self) {
        let announce = {
            let mut st = self.state.lock();
            let announce = !st.up || !st.logged_once;
            st.up = true;
            st.logged_once = true;
            if announce {
                self.cvar.notify_all();
            }
            announce
        };
        if announce {
            log::info!("cross-board bus peer up ({})", self.peer);
        }
    }

    /// Record that a dial or active relay saw a peer connection failure. Logs
    /// `peer down` on `true -> false` (or first observation), wakes
    /// `monitor_peer` to start recovery probing, and returns whether the peer
    /// was previously considered `up`.
    fn mark_down(&self) -> bool {
        let (was_up, announce) = {
            let mut st = self.state.lock();
            let was_up = st.up;
            let announce = st.up || !st.logged_once;
            st.up = false;
            st.logged_once = true;
            self.cvar.notify_one();
            (was_up, announce)
        };
        if announce {
            log::warn!("cross-board bus peer down ({})", self.peer);
        }
        was_up
    }

    fn shutdown(&self) {
        let mut st = self.state.lock();
        st.shutdown = true;
        self.cvar.notify_all();
    }
}

/// Fixed-capacity circular byte buffer for zero-allocation raw forwarding.
struct RingBuf {
    data: Box<[u8; RING_CAPACITY]>,
    head: usize,
    len: usize,
}

impl RingBuf {
    fn new() -> Self {
        Self {
            data: Box::new([0u8; RING_CAPACITY]),
            head: 0,
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn is_full(&self) -> bool {
        self.len == RING_CAPACITY
    }

    /// Read available bytes from non-blocking `fd` into the free tail region.
    /// Returns `Ok(0)` on peer EOF.
    fn read_from(&mut self, fd: RawFd) -> io::Result<usize> {
        let free = RING_CAPACITY - self.len;
        if free == 0 {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        let tail = (self.head + self.len) % RING_CAPACITY;
        let contig = free.min(RING_CAPACITY - tail);
        // SAFETY: `fd` is a valid non-blocking socket; slice bounds are within `RING_CAPACITY`.
        let n = unsafe {
            libc::read(
                fd,
                self.data[tail..tail + contig].as_mut_ptr().cast(),
                contig,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        self.len += n;
        Ok(n)
    }

    /// Write buffered bytes from the contiguous head region to non-blocking `fd`.
    fn write_to(&mut self, fd: RawFd) -> io::Result<usize> {
        if self.len == 0 {
            return Ok(0);
        }
        let contig = self.len.min(RING_CAPACITY - self.head);
        // SAFETY: `fd` is a valid non-blocking socket; slice bounds are within `RING_CAPACITY`.
        let n = unsafe {
            libc::write(
                fd,
                self.data[self.head..self.head + contig].as_ptr().cast(),
                contig,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        self.head = (self.head + n) % RING_CAPACITY;
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
        Ok(n)
    }
}

enum PairPhase {
    Connecting {
        deadline: Instant,
        remaining_addrs: Vec<SocketAddr>,
    },
    Relaying,
}

struct BridgePair {
    id: u64,
    local: UnixStream,
    remote: TcpStream,
    phase: PairPhase,
    l2r: RingBuf,
    r2l: RingBuf,
    local_eof: bool,
    remote_eof: bool,
    local_shut_wr: bool,
    remote_shut_wr: bool,
    local_hup: bool,
    remote_hup: bool,
    peer_notified_down: bool,
    local_events: Option<u32>,
    remote_events: Option<u32>,
}

impl BridgePair {
    fn desired_local_events(&self) -> u32 {
        match self.phase {
            // Do not arm EPOLLRDHUP while dialing the remote peer: a client
            // that sends a burst + SHUT_WR immediately after connect must not
            // be torn down before TCP connects and we drain its data.
            PairPhase::Connecting { .. } => 0,
            PairPhase::Relaying => {
                let mut ev = 0u32;
                if !self.local_eof && !self.l2r.is_full() {
                    ev |= (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
                }
                if !self.r2l.is_empty() && !self.local_hup {
                    ev |= libc::EPOLLOUT as u32;
                }
                ev
            }
        }
    }

    fn desired_remote_events(&self) -> u32 {
        match self.phase {
            PairPhase::Connecting { .. } => (libc::EPOLLOUT | libc::EPOLLRDHUP) as u32,
            PairPhase::Relaying => {
                let mut ev = 0u32;
                if !self.remote_eof && !self.r2l.is_full() {
                    ev |= (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
                }
                if !self.l2r.is_empty() && !self.remote_hup {
                    ev |= libc::EPOLLOUT as u32;
                }
                ev
            }
        }
    }

    fn sync_fd(
        epoll: &Epoll,
        fd: RawFd,
        token: u64,
        current: &mut Option<u32>,
        want: u32,
    ) -> io::Result<()> {
        if *current == Some(want) {
            return Ok(());
        }
        match *current {
            None => {
                epoll.add(fd, want, token)?;
                *current = Some(want);
            }
            Some(_) => {
                epoll.modify(fd, want, token)?;
                *current = Some(want);
            }
        }
        Ok(())
    }

    fn sync_epoll(&mut self, epoll: &Epoll) -> io::Result<()> {
        let want_local = self.desired_local_events();
        Self::sync_fd(
            epoll,
            self.local.as_raw_fd(),
            local_token(self.id),
            &mut self.local_events,
            want_local,
        )?;
        let want_remote = self.desired_remote_events();
        Self::sync_fd(
            epoll,
            self.remote.as_raw_fd(),
            remote_token(self.id),
            &mut self.remote_events,
            want_remote,
        )?;
        Ok(())
    }
}

/// Serve the local UDS, raw-forwarding every client connection to `peer` over
/// TCP until a fatal listener error occurs.
pub fn serve_bridge(peer: &str, listener: UnixListener) -> io::Result<()> {
    serve_bridge_until(peer, listener, StopHandle::new()?)
}

/// Serve the local UDS, raw-forwarding every client connection to `peer` over
/// TCP on a single `epoll` event loop until `stop` is signaled or a fatal
/// listener error occurs.
pub fn serve_bridge_until(peer: &str, listener: UnixListener, stop: StopHandle) -> io::Result<()> {
    let epoll = Epoll::new()?;
    listener.set_nonblocking(true)?;
    epoll.add(stop.raw_fd(), libc::EPOLLIN as u32, TOKEN_STOP)?;
    epoll.add(listener.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_LISTENER)?;

    let health = Arc::new(PeerHealth::new(peer));
    let monitor = {
        let health = Arc::clone(&health);
        thread::Builder::new()
            .name("scootie-bridge-monitor".into())
            .spawn(move || monitor_peer(&health))?
    };

    let mut pairs: HashMap<u64, BridgePair> = HashMap::new();
    let mut next_pair_id: u64 = 1;
    let mut backoff = AcceptBackoff::new();
    let mut cap_log = LogRateLimit::default();
    let mut accept_paused_until: Option<Instant> = None;
    let mut listener_armed = true;
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; MAX_EVENTS];

    let result = loop {
        if stop.is_stopped() {
            break Ok(());
        }

        let now = Instant::now();
        if let Some(until) = accept_paused_until {
            if now >= until {
                accept_paused_until = None;
                if !listener_armed {
                    if let Err(e) =
                        epoll.add(listener.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_LISTENER)
                    {
                        break Err(e);
                    }
                    listener_armed = true;
                }
            }
        }

        // Expire any timed-out non-blocking TCP connects and compute next timer.
        let mut expired = Vec::new();
        let mut next_wake = accept_paused_until;
        for (&id, pair) in &pairs {
            if let PairPhase::Connecting { deadline, .. } = pair.phase {
                if now >= deadline {
                    expired.push(id);
                } else {
                    next_wake = Some(match next_wake {
                        Some(prev) => prev.min(deadline),
                        None => deadline,
                    });
                }
            }
        }
        for id in expired {
            if let Some(pair) = pairs.remove(&id) {
                epoll.delete(pair.local.as_raw_fd());
                epoll.delete(pair.remote.as_raw_fd());
                let was_up = health.mark_down();
                if was_up {
                    log::warn!(
                        "scootie-broker bridge: peer {peer} connect timed out after {CLIENT_ATTEMPT_TIMEOUT:?}"
                    );
                }
            }
        }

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
            if token == TOKEN_STOP {
                drain_eventfd(stop.raw_fd());
                stop.stop();
                break;
            }
            if token == TOKEN_LISTENER {
                match accept_clients(
                    &listener,
                    peer,
                    &epoll,
                    &health,
                    &mut pairs,
                    &mut next_pair_id,
                    &mut backoff,
                    &mut cap_log,
                ) {
                    Ok(Some(pause_until)) => {
                        if listener_armed {
                            epoll.delete(listener.as_raw_fd());
                            listener_armed = false;
                        }
                        accept_paused_until = Some(pause_until);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        cleanup_pairs(&epoll, &mut pairs);
                        health.shutdown();
                        let _ = monitor.join();
                        return Err(e);
                    }
                }
                continue;
            }

            let pair_id = token >> 1;
            let is_remote = (token & 1) != 0;
            handle_pair_event(&epoll, &health, peer, &mut pairs, pair_id, is_remote, mask);
        }
    };

    cleanup_pairs(&epoll, &mut pairs);
    health.shutdown();
    let _ = monitor.join();
    result
}

fn cleanup_pairs(epoll: &Epoll, pairs: &mut HashMap<u64, BridgePair>) {
    for (_, pair) in pairs.drain() {
        epoll.delete(pair.local.as_raw_fd());
        epoll.delete(pair.remote.as_raw_fd());
    }
}

fn resolve_peer(peer: &str) -> io::Result<Vec<SocketAddr>> {
    if let Ok(addr) = peer.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }
    let addrs: Vec<SocketAddr> = peer.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{peer} resolves to no address"),
        ));
    }
    Ok(addrs)
}

/// Initiate a non-blocking `SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC` TCP
/// connect with `TCP_NODELAY`. Returns `(stream, true)` if already connected,
/// `(stream, false)` if `EINPROGRESS`.
fn start_nonblocking_tcp(addr: SocketAddr) -> io::Result<(TcpStream, bool)> {
    let family = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: valid socket(2) arguments.
    let fd = unsafe {
        libc::socket(
            family,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created valid TCP descriptor.
    let stream = unsafe { TcpStream::from_raw_fd(fd) };
    let _ = stream.set_nodelay(true);

    let rc = match addr {
        SocketAddr::V4(v4) => {
            let sa = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: valid pointer to initialized `sockaddr_in`.
            unsafe {
                libc::connect(
                    fd,
                    (&sa as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let sa = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                },
                sin6_scope_id: v6.scope_id(),
            };
            // SAFETY: valid pointer to initialized `sockaddr_in6`.
            unsafe {
                libc::connect(
                    fd,
                    (&sa as *const libc::sockaddr_in6).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc == 0 {
        return Ok((stream, true));
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EINPROGRESS) {
        Ok((stream, false))
    } else {
        Err(err)
    }
}

#[allow(clippy::too_many_arguments)]
fn accept_clients(
    listener: &UnixListener,
    peer: &str,
    epoll: &Epoll,
    health: &PeerHealth,
    pairs: &mut HashMap<u64, BridgePair>,
    next_pair_id: &mut u64,
    backoff: &mut AcceptBackoff,
    cap_log: &mut LogRateLimit,
) -> io::Result<Option<Instant>> {
    loop {
        match listener.accept() {
            Ok((local, _)) => {
                backoff.reset();
                if pairs.len() >= MAX_CONNECTIONS {
                    if let Some(suppressed) = cap_log.check(Instant::now(), CAP_LOG_RATE_LIMIT) {
                        if suppressed == 0 {
                            log::warn!(
                                "scootie-broker bridge: max connections ({MAX_CONNECTIONS}) reached; rejecting client"
                            );
                        } else {
                            log::warn!(
                                "scootie-broker bridge: max connections ({MAX_CONNECTIONS}) reached; rejecting client ({suppressed} suppressed)"
                            );
                        }
                    }
                    drop(local);
                    continue;
                }
                if let Err(e) = local.set_nonblocking(true) {
                    log::debug!("scootie-broker bridge: local set_nonblocking failed: {e}");
                    continue;
                }
                let mut addrs = health.cached_addrs();
                if addrs.is_empty() {
                    let was_up = health.mark_down();
                    if was_up {
                        log::warn!("scootie-broker bridge: peer {peer} has no resolved address");
                    }
                    continue;
                }
                let mut connected: Option<(TcpStream, bool, Vec<SocketAddr>)> = None;
                let mut last_err = None;
                while !addrs.is_empty() {
                    let addr = addrs.remove(0);
                    match start_nonblocking_tcp(addr) {
                        Ok((stream, ready)) => {
                            connected = Some((stream, ready, addrs));
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                let Some((remote, ready, remaining_addrs)) = connected else {
                    let was_up = health.mark_down();
                    if was_up {
                        if let Some(e) = last_err {
                            log::warn!("scootie-broker bridge: peer {peer} unreachable: {e}");
                        }
                    }
                    continue;
                };

                let id = *next_pair_id;
                *next_pair_id += 1;
                let phase = if ready {
                    health.mark_up();
                    PairPhase::Relaying
                } else {
                    PairPhase::Connecting {
                        deadline: Instant::now() + CLIENT_ATTEMPT_TIMEOUT,
                        remaining_addrs,
                    }
                };

                let mut pair = BridgePair {
                    id,
                    local,
                    remote,
                    phase,
                    l2r: RingBuf::new(),
                    r2l: RingBuf::new(),
                    local_eof: false,
                    remote_eof: false,
                    local_shut_wr: false,
                    remote_shut_wr: false,
                    local_hup: false,
                    remote_hup: false,
                    peer_notified_down: false,
                    local_events: None,
                    remote_events: None,
                };
                if let Err(e) = pair.sync_epoll(epoll) {
                    epoll.delete(pair.local.as_raw_fd());
                    epoll.delete(pair.remote.as_raw_fd());
                    log::debug!("scootie-broker bridge: epoll ADD pair failed: {e}");
                    continue;
                }
                pairs.insert(id, pair);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => match classify_accept_error(&e) {
                AcceptErrorKind::Transient => {
                    backoff.log_transient("scootie-broker bridge: Unix", &e);
                }
                AcceptErrorKind::Backoff => {
                    let delay = backoff.record_backoff("scootie-broker bridge: Unix", &e);
                    return Ok(Some(Instant::now() + delay));
                }
                AcceptErrorKind::Fatal => return Err(e),
            },
        }
    }
}

enum CloseCause {
    LocalEnded,
    PeerFailed(String),
}

fn handle_pair_event(
    epoll: &Epoll,
    health: &PeerHealth,
    peer: &str,
    pairs: &mut HashMap<u64, BridgePair>,
    pair_id: u64,
    is_remote: bool,
    mask: u32,
) {
    let close = {
        let Some(pair) = pairs.get_mut(&pair_id) else {
            return;
        };

        match pair.phase {
            PairPhase::Connecting { .. } => {
                handle_connecting_event(epoll, health, pair, is_remote, mask)
            }
            PairPhase::Relaying => {
                handle_relaying_event(epoll, health, peer, pair, is_remote, mask)
            }
        }
    };

    if let Some(cause) = close {
        if let Some(pair) = pairs.remove(&pair_id) {
            epoll.delete(pair.local.as_raw_fd());
            epoll.delete(pair.remote.as_raw_fd());
        }
        if let CloseCause::PeerFailed(reason) = cause {
            let was_up = health.mark_down();
            if was_up {
                log::warn!("scootie-broker bridge: peer {peer} unreachable: {reason}");
            } else {
                log::debug!("scootie-broker bridge: relay to {peer} ended: {reason}");
            }
        }
    }
}

fn handle_connecting_event(
    epoll: &Epoll,
    health: &PeerHealth,
    pair: &mut BridgePair,
    is_remote: bool,
    mask: u32,
) -> Option<CloseCause> {
    if !is_remote {
        if (mask & ((libc::EPOLLERR | libc::EPOLLHUP) as u32)) != 0 {
            return Some(CloseCause::LocalEnded);
        }
        return None;
    }

    let connect_err = match pair.remote.take_error() {
        Ok(None) if (mask & (libc::EPOLLERR as u32)) == 0 => None,
        Ok(Some(e)) => Some(e),
        Ok(None) => Some(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "peer connect failed",
        )),
        Err(e) => Some(e),
    };

    if let Some(err) = connect_err {
        // Try any remaining resolved addresses before failing the pair.
        let remaining = match &mut pair.phase {
            PairPhase::Connecting {
                remaining_addrs, ..
            } => std::mem::take(remaining_addrs),
            PairPhase::Relaying => Vec::new(),
        };
        let mut iter = remaining.into_iter();
        while let Some(next_addr) = iter.next() {
            match start_nonblocking_tcp(next_addr) {
                Ok((new_remote, ready)) => {
                    epoll.delete(pair.remote.as_raw_fd());
                    pair.remote_events = None;
                    pair.remote = new_remote;
                    if ready {
                        health.mark_up();
                        pair.phase = PairPhase::Relaying;
                    } else if let PairPhase::Connecting {
                        remaining_addrs, ..
                    } = &mut pair.phase
                    {
                        *remaining_addrs = iter.collect();
                    }
                    if pair.sync_epoll(epoll).is_err() {
                        return Some(CloseCause::LocalEnded);
                    }
                    return None;
                }
                Err(_) => continue,
            }
        }
        return Some(CloseCause::PeerFailed(err.to_string()));
    }

    health.mark_up();
    pair.phase = PairPhase::Relaying;
    if pair.sync_epoll(epoll).is_err() {
        return Some(CloseCause::LocalEnded);
    }
    None
}

fn handle_relaying_event(
    epoll: &Epoll,
    health: &PeerHealth,
    peer: &str,
    pair: &mut BridgePair,
    is_remote: bool,
    mask: u32,
) -> Option<CloseCause> {
    let local_fd = pair.local.as_raw_fd();
    let remote_fd = pair.remote.as_raw_fd();

    if (mask & (libc::EPOLLERR as u32)) != 0 {
        return if is_remote {
            Some(CloseCause::PeerFailed("peer socket error".into()))
        } else {
            Some(CloseCause::LocalEnded)
        };
    }

    if !is_remote {
        if !pair.local_eof
            && (mask & ((libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLHUP) as u32)) != 0
        {
            for _ in 0..16 {
                match pump_read(&mut pair.l2r, local_fd) {
                    PumpRead::Drained => {
                        if let Err(e) = pump_write(&mut pair.l2r, remote_fd) {
                            return Some(CloseCause::PeerFailed(format!("peer write: {e}")));
                        }
                        if (mask & ((libc::EPOLLRDHUP | libc::EPOLLHUP) as u32)) != 0 {
                            pair.local_eof = true;
                        }
                        break;
                    }
                    PumpRead::Full => {
                        if let Err(e) = pump_write(&mut pair.l2r, remote_fd) {
                            return Some(CloseCause::PeerFailed(format!("peer write: {e}")));
                        }
                        if !pair.l2r.is_empty() {
                            break;
                        }
                    }
                    PumpRead::Eof => {
                        pair.local_eof = true;
                        if let Err(e) = pump_write(&mut pair.l2r, remote_fd) {
                            return Some(CloseCause::PeerFailed(format!("peer write: {e}")));
                        }
                        break;
                    }
                    PumpRead::Err(_) => {
                        let _ = pump_write(&mut pair.l2r, remote_fd);
                        return Some(CloseCause::LocalEnded);
                    }
                }
            }
        }
        if (mask & (libc::EPOLLOUT as u32)) != 0 && pump_write(&mut pair.r2l, local_fd).is_err() {
            return Some(CloseCause::LocalEnded);
        }
        if pair.local_eof && (mask & (libc::EPOLLHUP as u32)) != 0 {
            pair.local_hup = true;
        }
    } else {
        if !pair.remote_eof
            && (mask & ((libc::EPOLLIN | libc::EPOLLRDHUP | libc::EPOLLHUP) as u32)) != 0
        {
            for _ in 0..16 {
                match pump_read(&mut pair.r2l, remote_fd) {
                    PumpRead::Drained => {
                        if pump_write(&mut pair.r2l, local_fd).is_err() {
                            return Some(CloseCause::LocalEnded);
                        }
                        if (mask & ((libc::EPOLLRDHUP | libc::EPOLLHUP) as u32)) != 0 {
                            pair.remote_eof = true;
                        }
                        break;
                    }
                    PumpRead::Full => {
                        if pump_write(&mut pair.r2l, local_fd).is_err() {
                            return Some(CloseCause::LocalEnded);
                        }
                        if !pair.r2l.is_empty() {
                            break;
                        }
                    }
                    PumpRead::Eof => {
                        pair.remote_eof = true;
                        if pump_write(&mut pair.r2l, local_fd).is_err() {
                            return Some(CloseCause::LocalEnded);
                        }
                        break;
                    }
                    PumpRead::Err(e) => {
                        let _ = pump_write(&mut pair.r2l, local_fd);
                        return Some(CloseCause::PeerFailed(format!("peer read: {e}")));
                    }
                }
            }
        }
        if (mask & (libc::EPOLLOUT as u32)) != 0 {
            if let Err(e) = pump_write(&mut pair.l2r, remote_fd) {
                return Some(CloseCause::PeerFailed(format!("peer write: {e}")));
            }
        }
        if pair.remote_eof && (mask & (libc::EPOLLHUP as u32)) != 0 {
            pair.remote_hup = true;
        }
    }

    if pair.local_eof && pair.l2r.is_empty() && !pair.remote_shut_wr {
        // SAFETY: `remote_fd` is a valid open TCP socket descriptor.
        unsafe {
            let _ = libc::shutdown(remote_fd, libc::SHUT_WR);
        }
        pair.remote_shut_wr = true;
    }
    if pair.remote_eof && pair.r2l.is_empty() && !pair.local_shut_wr {
        // SAFETY: `local_fd` is a valid open Unix socket descriptor.
        unsafe {
            let _ = libc::shutdown(local_fd, libc::SHUT_WR);
        }
        pair.local_shut_wr = true;
    }

    if pair.remote_eof && !pair.local_eof && !pair.peer_notified_down {
        pair.peer_notified_down = true;
        let was_up = health.mark_down();
        if was_up {
            log::warn!("scootie-broker bridge: peer {peer} unreachable: peer closed connection");
        } else {
            log::debug!("scootie-broker bridge: relay to {peer} ended: peer closed connection");
        }
    }

    if (pair.local_eof && pair.remote_eof && pair.l2r.is_empty() && pair.r2l.is_empty())
        || (pair.local_hup && pair.local_eof && pair.l2r.is_empty())
        || (pair.remote_hup && pair.remote_eof && pair.r2l.is_empty())
    {
        return Some(CloseCause::LocalEnded);
    }

    if pair.sync_epoll(epoll).is_err() {
        return Some(CloseCause::LocalEnded);
    }
    None
}

enum PumpRead {
    Drained,
    Full,
    Eof,
    Err(io::Error),
}

fn pump_read(ring: &mut RingBuf, fd: RawFd) -> PumpRead {
    while !ring.is_full() {
        match ring.read_from(fd) {
            Ok(0) => return PumpRead::Eof,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return PumpRead::Drained,
            Err(e) => return PumpRead::Err(e),
        }
    }
    PumpRead::Full
}

fn pump_write(ring: &mut RingBuf, fd: RawFd) -> io::Result<()> {
    while !ring.is_empty() {
        match ring.write_to(fd) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "socket write returned zero",
                ))
            }
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Event-driven peer monitor: sleeps with zero probes while `health.up == true`,
/// resolves hostnames off-reactor, and probes with exponential backoff (50 ms -> 2 s)
/// only while `health.up == false`.
fn monitor_peer(health: &PeerHealth) {
    let mut backoff = BACKOFF_START;
    let mut dns_warned = false;
    loop {
        {
            let mut st = health.state.lock();
            while st.up && !st.shutdown {
                health.cvar.wait(&mut st);
            }
            if st.shutdown {
                return;
            }
        }

        let addrs = match resolve_peer(&health.peer) {
            Ok(a) => {
                dns_warned = false;
                health.set_addrs(a.clone());
                a
            }
            Err(e) => {
                if !dns_warned {
                    log::warn!(
                        "scootie-broker: bridge: peer {} unresolvable: {e}",
                        health.peer
                    );
                    dns_warned = true;
                }
                Vec::new()
            }
        };

        let reachable = addrs.iter().any(|addr| {
            TcpStream::connect_timeout(addr, CONNECT_TIMEOUT.min(CLIENT_ATTEMPT_TIMEOUT)).is_ok()
        });

        if reachable {
            health.mark_up();
            backoff = BACKOFF_START;
        } else {
            health.mark_down();
            let mut st = health.state.lock();
            if !st.up && !st.shutdown {
                let _ = health.cvar.wait_for(&mut st, backoff);
            }
            if st.shutdown {
                return;
            }
            if st.up {
                backoff = BACKOFF_START;
            } else {
                backoff = (backoff * 2).min(BACKOFF_MAX);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn healthy_peer_is_not_reprobed_until_marked_down() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop_accept = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_thread = {
            let accepts = Arc::clone(&accepts);
            let stop_accept = Arc::clone(&stop_accept);
            thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop_accept.load(Ordering::SeqCst) {
                        break;
                    }
                    if conn.is_ok() {
                        accepts.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        };

        let health = Arc::new(PeerHealth::new(addr.to_string()));
        let monitor = {
            let health = Arc::clone(&health);
            thread::spawn(move || monitor_peer(&health))
        };

        // Initial startup probes once and marks peer up.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !health.is_up() || accepts.load(Ordering::SeqCst) < 1 {
            assert!(Instant::now() < deadline, "monitor never marked peer up");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(accepts.load(Ordering::SeqCst), 1);

        // While healthy, monitor stays parked on the condvar with zero probes.
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "monitor probed a healthy peer repeatedly"
        );

        // Marking down wakes monitor for one recovery probe, then parks again.
        assert!(health.mark_down());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !health.is_up() || accepts.load(Ordering::SeqCst) < 2 {
            assert!(
                Instant::now() < deadline,
                "monitor never re-probed after mark_down"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        health.shutdown();
        monitor.join().unwrap();
        stop_accept.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
        accept_thread.join().unwrap();
    }

    #[test]
    fn down_peer_recovers_and_stops_probing() {
        let probe_bind = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe_bind.local_addr().unwrap();
        drop(probe_bind);

        let health = Arc::new(PeerHealth::new(addr.to_string()));
        let monitor = {
            let health = Arc::clone(&health);
            thread::spawn(move || monitor_peer(&health))
        };

        // Wait until monitor has attempted at least one failed probe.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !health.state.lock().logged_once {
            assert!(Instant::now() < deadline, "monitor never probed down peer");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!health.is_up());

        // Bring peer online and verify recovery with exactly one connect.
        let listener = TcpListener::bind(addr).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop_accept = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept_thread = {
            let accepts = Arc::clone(&accepts);
            let stop_accept = Arc::clone(&stop_accept);
            thread::spawn(move || {
                for conn in listener.incoming() {
                    if stop_accept.load(Ordering::SeqCst) {
                        break;
                    }
                    if conn.is_ok() {
                        accepts.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        while !health.is_up() {
            assert!(
                Instant::now() < deadline,
                "monitor never detected peer recovery"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "monitor kept probing after recovery"
        );

        health.shutdown();
        monitor.join().unwrap();
        stop_accept.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
        accept_thread.join().unwrap();
    }

    #[test]
    fn large_burst_plus_immediate_fin_under_backpressure_delivers_all_bytes() {
        use std::io::{Read, Write};
        use std::net::Shutdown;

        // 128 KiB (> 8x the 16 KiB bridge ring buffer) guarantees ring-full
        // backpressure while the peer FIN is already queued in the kernel.
        const BURST_LEN: usize = 128 * 1024;
        let expected_c2s: Vec<u8> = (0..BURST_LEN).map(|i| ((i * 31) & 0xff) as u8).collect();
        let expected_s2c: Vec<u8> = (0..BURST_LEN)
            .map(|i| ((i * 17 + 5) & 0xff) as u8)
            .collect();

        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();

        let dir = std::env::temp_dir().join(format!("scootie-bridge-fin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bridge.sock");
        let uds_listener = UnixListener::bind(&sock_path).unwrap();

        let stop = StopHandle::new().unwrap();
        let br_stop = stop.clone();
        let peer_str = tcp_addr.to_string();
        let bridge_thread =
            thread::spawn(move || serve_bridge_until(&peer_str, uds_listener, br_stop));

        // Server accepts one real client connection (skipping monitor_peer probe),
        // deliberately pauses to build ring-buffer backpressure, reads until EOF,
        // then blasts 128 KiB back + immediate FIN.
        let exp_c2s = expected_c2s.clone();
        let exp_s2c = expected_s2c.clone();
        let server_thread = thread::spawn(move || {
            for incoming in tcp_listener.incoming() {
                let mut stream = incoming.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                // Wait briefly so the client's burst + FIN fills the bridge ring
                // buffer and exercises EPOLLRDHUP suppression under backpressure.
                thread::sleep(Duration::from_millis(60));
                let mut got = Vec::new();
                stream.read_to_end(&mut got).unwrap();
                if got.is_empty() {
                    // monitor_peer probe closed immediately; wait for the client relay.
                    continue;
                }
                assert_eq!(got.len(), exp_c2s.len(), "c2s burst truncated");
                assert_eq!(got, exp_c2s, "c2s burst content mismatch");

                // Blast 128 KiB back and immediately FIN while local client pauses.
                stream.write_all(&exp_s2c).unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                return;
            }
        });

        let mut local = UnixStream::connect(&sock_path).unwrap();
        local
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        local.write_all(&expected_c2s).unwrap();
        local.shutdown(Shutdown::Write).unwrap();

        // Pause before reading the server's reply so r2l also hits backpressure
        // while the server's FIN is already in flight.
        thread::sleep(Duration::from_millis(120));
        let mut got_reply = Vec::new();
        local.read_to_end(&mut got_reply).unwrap();
        assert_eq!(got_reply.len(), expected_s2c.len(), "s2c burst truncated");
        assert_eq!(got_reply, expected_s2c, "s2c burst content mismatch");

        server_thread.join().unwrap();
        stop.stop();
        bridge_thread.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_close_after_shut_wr_tears_down_bridge_pair_and_remote() {
        use std::io::{Read, Write};
        use std::net::Shutdown;

        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();

        let dir = std::env::temp_dir().join(format!(
            "scootie-bridge-shutwr-close-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bridge.sock");
        let uds_listener = UnixListener::bind(&sock_path).unwrap();

        let stop = StopHandle::new().unwrap();
        let br_stop = stop.clone();
        let peer_str = tcp_addr.to_string();
        let bridge_thread =
            thread::spawn(move || serve_bridge_until(&peer_str, uds_listener, br_stop));

        // Remote server accepts the relay, reads the client's half-closed request,
        // keeps its own write half open, and later checks that the bridge tears
        // down the TCP socket once the local client closes completely.
        let (tx_ready, rx_ready) = std::sync::mpsc::channel();
        let (tx_closed, rx_closed) = std::sync::mpsc::channel();
        let server_thread = thread::spawn(move || {
            for incoming in tcp_listener.incoming() {
                let mut stream = incoming.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut req = Vec::new();
                stream.read_to_end(&mut req).unwrap();
                if req.is_empty() {
                    continue;
                }
                assert_eq!(req, b"half-closed");
                tx_ready.send(()).unwrap();
                // Wait for the client to drop its socket after SHUT_WR, then
                // verify writing to the remote TCP socket fails (EPIPE/ECONNRESET)
                // because the bridge closed its remote fd.
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut torn_down = false;
                while Instant::now() < deadline {
                    if stream.write_all(b"probe").is_err() {
                        torn_down = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                tx_closed.send(torn_down).unwrap();
                return;
            }
        });

        let mut local = UnixStream::connect(&sock_path).unwrap();
        local.write_all(b"half-closed").unwrap();
        local.shutdown(Shutdown::Write).unwrap();

        // Wait until remote observed our SHUT_WR (so bridge now has local_eof=true
        // and local_events=Some(0)).
        rx_ready.recv_timeout(Duration::from_secs(2)).unwrap();
        // Now simulate a client crash / full close.
        drop(local);

        assert!(
            rx_closed.recv_timeout(Duration::from_secs(2)).unwrap(),
            "bridge leaked pair after client closed following SHUT_WR"
        );
        server_thread.join().unwrap();
        stop.stop();
        bridge_thread.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hostname_peer_resolves_off_reactor_via_monitor() {
        use std::io::{Read, Write};
        let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp_listener.local_addr().unwrap().port();
        let peer_str = format!("localhost:{port}");

        let dir = std::env::temp_dir().join(format!(
            "scootie-bridge-dns-{}-{}",
            std::process::id(),
            port
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("bridge.sock");
        let uds_listener = UnixListener::bind(&sock_path).unwrap();

        let stop = StopHandle::new().unwrap();
        let br_stop = stop.clone();
        let peer_srv = peer_str.clone();
        let bridge_thread =
            thread::spawn(move || serve_bridge_until(&peer_srv, uds_listener, br_stop));

        let server_thread = thread::spawn(move || {
            for incoming in tcp_listener.incoming() {
                let mut stream = incoming.unwrap();
                let mut buf = [0u8; 4];
                if stream.read_exact(&mut buf).is_ok() && &buf == b"ping" {
                    stream.write_all(b"pong").unwrap();
                    return;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut echoed = false;
        while Instant::now() < deadline {
            if let Ok(mut local) = UnixStream::connect(&sock_path) {
                let _ = local.set_read_timeout(Some(Duration::from_millis(500)));
                if local.write_all(b"ping").is_ok() {
                    let mut resp = [0u8; 4];
                    if local.read_exact(&mut resp).is_ok() && &resp == b"pong" {
                        echoed = true;
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(echoed, "bridge failed to relay via hostname {peer_str}");

        server_thread.join().unwrap();
        stop.stop();
        bridge_thread.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
