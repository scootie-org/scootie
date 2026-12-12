//! The **cross-board bus bridge** (UDS↔TCP relay).
//!
//! Each board exposes a local Unix socket (`/run/scootie/bus.sock`), and across
//! `usb0` (or the PPP fallback) a **broker-to-broker link carries the same
//! schema**. Only one board owns the datastore state; the other board serves
//! its local `/run/scootie/bus.sock` and *bridges* it over TCP to the owning
//! broker. This module is that bridge, and it reuses the envelope verbatim — the
//! TCP link carries exactly the bytes [`crate::wire`] frames for the Unix path,
//! so there is no second protocol.
//!
//! Shape: the **connecting** side runs `scootie-broker --bridge-connect <addr>`.
//! It binds the local UDS and, for every local client connection, dials the peer
//! and relays whole framed envelopes in both directions. The **listening** side
//! runs `scootie-broker --bridge-listen <addr>` (see [`crate::broker::serve_tcp`]);
//! it treats each accepted TCP connection as one more bus connection to itself.
//! So a client on the connecting board is a client of the owning broker, and
//! state push/subscribe, queues, topics, sets and RPC all cross unchanged.
//! Local callers never see TCP.
//!
//! # Reconnect behaviour
//!
//! A client gets **one capped attempt** (`CLIENT_ATTEMPT_TIMEOUT`, ≤ ~1 s):
//! if the peer cannot be relayed to now, the local client is closed
//! immediately, in microseconds when the network answers
//! `ENETUNREACH`/`ECONNREFUSED`. Retrying is not the waiting client's job —
//! `monitor_peer` owns it using event-driven liveness: while the peer is up,
//! `monitor_peer` sleeps on a condition variable with **zero** periodic TCP
//! probes. On initial startup or whenever a dial or active relay sees a peer
//! failure, `PeerHealth` transitions to down and wakes `monitor_peer`, which
//! probes with exponential backoff (50 ms → 2 s) until the peer answers again,
//! logging `peer up`/`peer down` transitions to the broker's stderr
//! (`/run/log/scootie-bus` on a board).
//!
//! A link lost *mid-session* tears down the local client connection it was
//! carrying; the bridge process and its UDS listener survive, and the next local
//! client re-dials. That makes the outage **loud** (the client sees EOF)
//! instead of silently stranding a session.
//!
//! Subscription state is per bridge connection and is **not replayed** after an
//! outage, so no-miss ordering stays the client's job (subscribe first, then
//! snapshot with `get`).

use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use capnp::serialize;
use parking_lot::{Condvar, Mutex};

use crate::wire;

/// Per-attempt TCP connect timeout. `usb0` can be present but unresponsive; an
/// unbounded `connect` would stall a client for the kernel's own (~2 min) limit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The first retry delay, doubling up to [`BACKOFF_MAX`].
const BACKOFF_START: Duration = Duration::from_millis(50);
const BACKOFF_MAX: Duration = Duration::from_millis(2000);
/// The **whole** budget for a client's single dial attempt. One attempt, no
/// retry: a silent-but-routable peer still bounds the wait at ~1 s, while an
/// unroutable one (`ENETUNREACH`) fails in microseconds. Retries are
/// [`monitor_peer`]'s job, not the waiting client's.
const CLIENT_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(1000);

struct PeerHealthState {
    up: bool,
    logged_once: bool,
    shutdown: bool,
}

/// Event-driven liveness state shared between client relays and `monitor_peer`.
struct PeerHealth {
    peer: String,
    state: Mutex<PeerHealthState>,
    cvar: Condvar,
}

impl PeerHealth {
    fn new(peer: impl Into<String>) -> Self {
        Self {
            peer: peer.into(),
            state: Mutex::new(PeerHealthState {
                up: false,
                logged_once: false,
                shutdown: false,
            }),
            cvar: Condvar::new(),
        }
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

    /// Record that a dial or relay saw a peer connection failure. Logs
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

/// Serve the local UDS, bridging every client connection to `peer` over TCP.
///
/// Never returns while the listener is healthy: the bridge keeps serving across
/// peer outages (each client makes one capped attempt), so the local bus socket
/// is not lost when the link is. A background prober tracks and logs the peer's
/// state for the life of the process without polling while the peer is healthy.
pub fn serve_bridge(peer: &str, listener: UnixListener) -> std::io::Result<()> {
    let health = Arc::new(PeerHealth::new(peer));
    let monitor = {
        let health = Arc::clone(&health);
        thread::spawn(move || monitor_peer(&health))
    };

    let mut backoff = crate::broker::AcceptBackoff::new();
    let result = (|| {
        for stream in listener.incoming() {
            let Some(local) = crate::broker::accept_or_backoff(
                stream,
                "scootie-broker bridge: Unix",
                &mut backoff,
            )?
            else {
                continue;
            };
            let peer = peer.to_string();
            let health = Arc::clone(&health);
            thread::spawn(move || match dial(&peer) {
                Ok(remote) => {
                    health.mark_up();
                    match tunnel(local, remote) {
                        Ok(TunnelOutcome::LocalEnded) => {}
                        Ok(TunnelOutcome::PeerFailed(reason)) => {
                            health.mark_down();
                            log::debug!("scootie-broker bridge: relay to {peer} ended: {reason}");
                        }
                        Err(e) => {
                            log::debug!("scootie-broker bridge: relay to {peer} ended: {e}");
                        }
                    }
                }
                // While the prober already reports the peer down, one line
                // per client would fill `/run/log/scootie-bus` (the
                // crash-looping-client case) and say nothing new. Log only
                // a failure the prober has not named.
                Err(e) => {
                    let was_up = health.mark_down();
                    if was_up {
                        log::warn!("scootie-broker bridge: peer {peer} unreachable: {e}");
                    }
                }
            });
        }
        Ok(())
    })();

    health.shutdown();
    let _ = monitor.join();
    result
}

/// Event-driven peer monitor: sleeps with zero probes while `health.up == true`,
/// and probes with exponential backoff (50 ms → 2 s) only while `health.up == false`.
fn monitor_peer(health: &PeerHealth) {
    let addrs: Vec<SocketAddr> = match health.peer.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(e) => {
            log::warn!(
                "scootie-broker: bridge: peer {} unresolvable: {e}",
                health.peer
            );
            return;
        }
    };
    let mut backoff = BACKOFF_START;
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

/// Dial the peer **once**, across its addresses, within
/// [`CLIENT_ATTEMPT_TIMEOUT`]. No retry and no backoff: a client that cannot be
/// relayed now is failed now, and a silent-but-routable peer is bounded by the
/// shared deadline. Retrying belongs to [`monitor_peer`].
fn dial(peer: &str) -> std::io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = peer.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{peer} resolves to no address"),
        ));
    }
    let deadline = Instant::now() + CLIENT_ATTEMPT_TIMEOUT;
    let mut last: Option<std::io::Error> = None;
    for addr in &addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(addr, remaining.min(CONNECT_TIMEOUT)) {
            Ok(s) => {
                // Data is small and request/response; the link is not a
                // throughput path. Nagle off keeps RPC round-trips prompt.
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("{peer}: {CLIENT_ATTEMPT_TIMEOUT:?} attempt budget exhausted"),
        )
    }))
}

enum TunnelOutcome {
    LocalEnded,
    PeerFailed(String),
}

enum RelayEnd {
    ReadEof,
    ReadErr(std::io::Error),
    WriteErr(std::io::Error),
}

/// Relay whole framed envelopes between a local client and the peer broker
/// until either side ends. Two directions, each in its own thread; whichever
/// finishes first shuts the pair down, so one dead link can never leave the
/// other thread blocked on a read forever.
fn tunnel(local: UnixStream, remote: TcpStream) -> std::io::Result<TunnelOutcome> {
    let (tx, rx) = mpsc::channel::<TunnelOutcome>();

    let local_in = local.try_clone()?;
    let remote_out = remote.try_clone()?;
    let up = {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut from = BufReader::new(local_in);
            let mut to = remote_out;
            let outcome = match relay(&mut from, &mut to) {
                RelayEnd::ReadEof | RelayEnd::ReadErr(_) => TunnelOutcome::LocalEnded,
                RelayEnd::WriteErr(e) => TunnelOutcome::PeerFailed(format!("peer write: {e}")),
            };
            let _ = tx.send(outcome);
        })
    };

    let remote_in = remote.try_clone()?;
    let local_out = local.try_clone()?;
    let down = {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut from = BufReader::new(remote_in);
            let mut to = local_out;
            let outcome = match relay(&mut from, &mut to) {
                RelayEnd::ReadEof => TunnelOutcome::PeerFailed("peer closed connection".into()),
                RelayEnd::ReadErr(e) => TunnelOutcome::PeerFailed(format!("peer read: {e}")),
                RelayEnd::WriteErr(_) => TunnelOutcome::LocalEnded,
            };
            let _ = tx.send(outcome);
        })
    };
    drop(tx);

    // First side to finish decides the session is over; unblock the other.
    let outcome = rx.recv().unwrap_or(TunnelOutcome::LocalEnded);
    let _ = local.shutdown(std::net::Shutdown::Both);
    let _ = remote.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    let _ = down.join();
    Ok(outcome)
}

/// Copy one framed message at a time. `try_read_message`/`write_message` are the
/// same framing [`crate::wire`] uses on the UDS, so the link is transparent.
fn relay<R: Read, W: Write>(from: &mut R, to: &mut W) -> RelayEnd {
    loop {
        match wire::read(&mut *from) {
            Ok(None) => return RelayEnd::ReadEof,
            Err(e) => return RelayEnd::ReadErr(e),
            Ok(Some(msg)) => {
                if let Err(e) = serialize::write_message_segments(&mut *to, msg.get_segments())
                    .map_err(|e| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                    })
                {
                    return RelayEnd::WriteErr(e);
                }
                if let Err(e) = to.flush() {
                    return RelayEnd::WriteErr(e);
                }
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
        while !health.is_up() {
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
        while !health.is_up() {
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
}
