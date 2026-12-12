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
//! `monitor_peer` owns it, probing the peer in the background with bounded
//! backoff, logging `peer up`/`peer down` transitions to the broker's stderr
//! (`/run/log/scootie-bus` on a board), and the next local client dials the
//! peer afresh — so the link coming back needs no restart of anything.
//!
//! A link lost *mid-session* tears down the local client connection it was
//! carrying; the bridge process and its UDS listener survive, and the next local
//! client re-dials. That makes the outage **loud** (the client sees EOF)
//! instead of silently stranding a session.
//!
//! Failing fast means a client arriving during the peer's boot is failed and
//! retried by its owner (s6 restarts services; every bus client reconnects with
//! bounded backoff), while the background prober keeps outages visible and
//! recovery automatic.
//!
//! Subscription state is per bridge connection and is **not replayed** after an
//! outage, so no-miss ordering stays the client's job (subscribe first, then
//! snapshot with `get`).

use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use capnp::serialize;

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
/// While the peer answers, how often [`monitor_peer`] re-checks it. While it
/// does not, the probe uses [`BACKOFF_START`] doubling to [`BACKOFF_MAX`].
const PROBE_INTERVAL_UP: Duration = Duration::from_secs(5);

/// Serve the local UDS, bridging every client connection to `peer` over TCP.
///
/// Never returns while the listener is healthy: the bridge keeps serving across
/// peer outages (each client makes one capped attempt), so the local bus socket
/// is not lost when the link is. A background prober tracks and logs the peer's
/// state for the life of the process.
pub fn serve_bridge(peer: &str, listener: UnixListener) -> std::io::Result<()> {
    let peer_up = Arc::new(AtomicBool::new(false));
    {
        let peer = peer.to_string();
        let peer_up = Arc::clone(&peer_up);
        thread::spawn(move || monitor_peer(&peer, &peer_up));
    }
    for stream in listener.incoming() {
        let local = match stream {
            Ok(s) => s,
            Err(e) if crate::broker::is_transient_accept_error(&e) => {
                log::warn!("scootie-broker bridge: transient Unix accept error: {e}");
                if crate::broker::is_accept_resource_exhaustion(&e) {
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        let peer = peer.to_string();
        let peer_up = Arc::clone(&peer_up);
        thread::spawn(move || match dial(&peer) {
            Ok(remote) => {
                if let Err(e) = tunnel(local, remote) {
                    log::debug!("scootie-broker bridge: relay to {peer} ended: {e}");
                }
            }
            // While the prober already reports the peer down, one line
            // per client would fill `/run/log/scootie-bus` (the
            // crash-looping-client case) and say nothing new. Log only
            // a failure the prober has not named.
            Err(e) => {
                if peer_up.load(Ordering::Relaxed) {
                    log::warn!("scootie-broker bridge: peer {peer} unreachable: {e}");
                }
            }
        });
    }
    Ok(())
}

/// Keep an eye on the peer for the life of the bridge process and log every
/// state transition to stderr — on a board that is `/run/log/scootie-bus`, so an
/// outage names itself with no console attached.
///
/// The probe is a bare TCP connect that is dropped at once: it says only "the
/// peer's bridge listener answers", which is exactly what a client dial needs.
/// Recovery backoff is short (50 ms doubling to 2 s), so a returning link is
/// noticed within a couple of seconds and the next client is relayed promptly.
fn monitor_peer(peer: &str, up_flag: &AtomicBool) {
    let addrs: Vec<SocketAddr> = match peer.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(e) => {
            log::warn!("scootie-broker: bridge: peer {peer} unresolvable: {e}");
            return;
        }
    };
    let mut up: Option<bool> = None;
    let mut backoff = BACKOFF_START;
    loop {
        let reachable = addrs.iter().any(|addr| {
            TcpStream::connect_timeout(addr, CONNECT_TIMEOUT.min(CLIENT_ATTEMPT_TIMEOUT)).is_ok()
        });
        up_flag.store(reachable, Ordering::Relaxed);
        if up != Some(reachable) {
            if reachable { log::info!("cross-board bus peer up ({peer})"); }
            else { log::warn!("cross-board bus peer down ({peer})"); }
            up = Some(reachable);
        }
        if reachable {
            backoff = BACKOFF_START;
            thread::sleep(PROBE_INTERVAL_UP);
        } else {
            thread::sleep(backoff);
            backoff = (backoff * 2).min(BACKOFF_MAX);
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

/// Relay whole framed envelopes between a local client and the peer broker
/// until either side ends. Two directions, each in its own thread; whichever
/// finishes first shuts the pair down, so one dead link can never leave the
/// other thread blocked on a read forever.
fn tunnel(local: UnixStream, remote: TcpStream) -> std::io::Result<()> {
    let (tx, rx) = mpsc::channel::<()>();

    let local_in = local.try_clone()?;
    let remote_out = remote.try_clone()?;
    let up = {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut from = BufReader::new(local_in);
            let mut to = remote_out;
            let _ = relay(&mut from, &mut to);
            let _ = tx.send(());
        })
    };

    let remote_in = remote.try_clone()?;
    let local_out = local.try_clone()?;
    let down = {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut from = BufReader::new(remote_in);
            let mut to = local_out;
            let _ = relay(&mut from, &mut to);
            let _ = tx.send(());
        })
    };
    drop(tx);

    // First side to finish decides the session is over; unblock the other.
    let _ = rx.recv();
    let _ = local.shutdown(std::net::Shutdown::Both);
    let _ = remote.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
    let _ = down.join();
    Ok(())
}

/// Copy one framed message at a time. `try_read_message`/`write_message` are the
/// same framing [`crate::wire`] uses on the UDS, so the link is transparent.
fn relay<R: Read, W: Write>(from: &mut R, to: &mut W) -> std::io::Result<()> {
    loop {
        match wire::read(&mut *from)? {
            None => return Ok(()),
            Some(msg) => {
                serialize::write_message_segments(&mut *to, msg.get_segments()).map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                })?;
                to.flush()?;
            }
        }
    }
}
