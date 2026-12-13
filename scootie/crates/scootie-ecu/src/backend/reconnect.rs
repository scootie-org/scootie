//! Reconnect after suspend/resume: the socket dies with the MDB suspend, so the
//! device is rebuilt on a bounded backoff instead of being reported as a silent
//! controller.
//!
//! The reconnect loop is clock-injected so the schedule is deterministic on the
//! host, and the [`CanTransport`] seam makes open/read/write failures
//! injectable.
//!
//! Two latches are deliberately separate:
//!
//! * `open` — the socket is usable; a transport return failed, so it was closed
//!   and a reopen is scheduled.
//! * `unavailable` — set by that failure or by a failed open, cleared only by
//!   [`CanDevice::note_frame_accepted`] on a recognised, well-formed frame.
//!   It is clear at construction: an unheard controller is not a failed
//!   transport, and its probe must still be transmitted. A socket that will not
//!   open is a failed transport, though, so that attempt latches it.
//!   Reopening alone never clears it: a fresh socket proves nothing until the
//!   controller is heard from.
//!
//! Reconnect never touches [`Ecu`](crate::decode::Ecu) liveness or the last
//! frame timestamp; those are updated only by a decoded frame.

use std::io;
use std::os::unix::io::RawFd;

use crate::backend::socketcan::SocketCanDevice;
use crate::can::{CanDevice, Frame, LinkLevel, LinkSample};

/// Initial backoff before retrying a failed CAN socket open.
pub const RECONNECT_INITIAL_MS: u64 = 500;
/// Maximum backoff between CAN socket reopen attempts.
pub const RECONNECT_MAX_MS: u64 = 10_000;
/// The transport cause the watchdog reports while the socket is unavailable.
pub const UNAVAILABLE_CAUSE: &str = "CAN receive socket unavailable; awaiting valid ECU traffic";

/// The socket operations the reconnect loop owns, so every failure mode is
/// injectable on the host. The production implementation wraps
/// [`SocketCanDevice`].
///
/// `Ok(None)` from [`CanTransport::read`] is the empty-queue signal;
/// `EAGAIN`/`EWOULDBLOCK`/`EINTR` are consumed inside [`SocketCanDevice::read_frame`]
/// and never surface here as failures.
pub trait CanTransport {
    fn open(&mut self) -> io::Result<()>;
    fn read(&mut self) -> io::Result<Option<Frame>>;
    fn write(&mut self, frame: &Frame) -> io::Result<()>;
    fn close(&mut self) -> io::Result<()>;
    /// The link sample for the currently open socket; `None` when the transport
    /// has no link knowledge.
    fn link_sample(&mut self) -> Option<LinkSample> {
        None
    }
    /// Raw file descriptor of the open CAN socket for `poll(2)`, when available.
    fn raw_fd(&self) -> Option<RawFd> {
        None
    }
}

/// The shipped transport: raw [`SocketCanDevice`], opened on demand and dropped
/// by [`CanTransport::close`].
pub struct SocketCanTransport {
    ifname: String,
    dev: Option<SocketCanDevice>,
}

impl SocketCanTransport {
    pub fn new(ifname: impl Into<String>) -> SocketCanTransport {
        SocketCanTransport {
            ifname: ifname.into(),
            dev: None,
        }
    }

    fn not_open() -> io::Error {
        io::Error::new(io::ErrorKind::NotConnected, "CAN socket is not open")
    }
}

impl CanTransport for SocketCanTransport {
    fn open(&mut self) -> io::Result<()> {
        // Drop any previous socket before binding a fresh one; the kernel
        // releases the old binding with the fd.
        self.dev = None;
        self.dev = Some(SocketCanDevice::open(&self.ifname)?);
        Ok(())
    }

    fn read(&mut self) -> io::Result<Option<Frame>> {
        match self.dev.as_mut() {
            Some(dev) => dev.read_frame(),
            None => Err(Self::not_open()),
        }
    }

    fn write(&mut self, frame: &Frame) -> io::Result<()> {
        match self.dev.as_ref() {
            Some(dev) => dev.write_frame(frame),
            None => Err(Self::not_open()),
        }
    }

    fn close(&mut self) -> io::Result<()> {
        self.dev = None;
        Ok(())
    }

    fn link_sample(&mut self) -> Option<LinkSample> {
        self.dev.as_mut().and_then(|dev| dev.link_sample())
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.dev.as_ref().map(SocketCanDevice::raw_fd)
    }
}

/// One lifecycle line the wrapper would write. The owner is the sink: the
/// wrapper never prints, so the schedule is testable without a journal.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReconnectLog {
    pub level: LinkLevel,
    pub line: String,
}

/// A [`CanDevice`] that rebuilds its socket whenever the transport fails,
/// using a 500 ms × 2^n backoff schedule capped at 10 s.
pub struct ReconnectingCanDevice<T: CanTransport> {
    transport: T,
    now: Box<dyn Fn() -> u64>,
    /// The socket is open and usable.
    open: bool,
    /// Latched from a transport failure or a failed open; cleared only by an
    /// accepted frame. Starts clear: no transport has failed yet, and the
    /// watchdog must be able to probe a controller that has never spoken.
    unavailable: bool,
    /// When the next open attempt is due (`None` while open).
    retry_at_ms: Option<u64>,
    /// The wait to schedule if the current open attempt fails. Doubles after
    /// each failed reopen and resets to [`RECONNECT_INITIAL_MS`] on success.
    next_wait_ms: u64,
    /// Whether a socket has ever been opened, which distinguishes the initial
    /// connect from a reconnect in the log.
    opened_once: bool,
    /// A graceful stop closed the transport; never reopen.
    stopped: bool,
    logs: Vec<ReconnectLog>,
}

impl<T: CanTransport> ReconnectingCanDevice<T> {
    /// Wrap `transport`; the first receive/link sample attempts the initial
    /// open. `now` is the injected monotonic clock in milliseconds.
    pub fn new(transport: T, now: impl Fn() -> u64 + 'static) -> ReconnectingCanDevice<T> {
        ReconnectingCanDevice {
            transport,
            now: Box::new(now),
            open: false,
            unavailable: false,
            retry_at_ms: Some(0),
            next_wait_ms: RECONNECT_INITIAL_MS,
            opened_once: false,
            stopped: false,
            logs: Vec::new(),
        }
    }

    /// Close the socket and stay closed.
    /// The next receive does not reopen: this device belongs to the process
    /// that is exiting.
    pub fn shutdown(&mut self) {
        self.stopped = true;
        let _ = self.transport.close();
        self.open = false;
        self.unavailable = false;
        self.retry_at_ms = None;
    }

    /// When the next reopen attempt is due; `None` while the socket is open.
    pub fn retry_at_ms(&self) -> Option<u64> {
        self.retry_at_ms
    }

    /// Raw file descriptor of the currently open CAN socket for `poll(2)`.
    pub fn raw_fd(&self) -> Option<RawFd> {
        if self.open {
            self.transport.raw_fd()
        } else {
            None
        }
    }

    /// Take the lifecycle lines produced so far.
    pub fn drain_logs(&mut self) -> Vec<ReconnectLog> {
        std::mem::take(&mut self.logs)
    }

    fn log(&mut self, level: LinkLevel, line: String) {
        self.logs.push(ReconnectLog { level, line });
    }

    /// Attempt the scheduled reopen if one is due. Timing comes from the
    /// injected clock, never from `sleep`.
    fn refresh(&mut self) {
        if self.open || self.stopped {
            return;
        }
        let now = (self.now)();
        if let Some(at) = self.retry_at_ms {
            if now < at {
                return;
            }
        }
        match self.transport.open() {
            Ok(()) => {
                self.open = true;
                self.retry_at_ms = None;
                self.next_wait_ms = RECONNECT_INITIAL_MS;
                let line = if self.opened_once {
                    "CAN bus reconnected"
                } else {
                    "CAN bus connected"
                };
                self.opened_once = true;
                self.log(LinkLevel::Info, line.to_string());
            }
            Err(e) => {
                // A failed open is a transport failure like any other: latch
                // it so the watchdog reports the cause and TX stays blocked
                // instead of probing a socket that is not there.
                self.unavailable = true;
                // The wait that just elapsed leads this attempt; the next wait
                // doubles from here, capped at RECONNECT_MAX_MS.
                self.retry_at_ms = Some(now.saturating_add(self.next_wait_ms));
                self.next_wait_ms = (self.next_wait_ms * 2).min(RECONNECT_MAX_MS);
                self.log(LinkLevel::Warn, format!("failed to recreate CAN bus: {e}"));
            }
        }
    }

    /// A transport return failed: close, latch unavailability, and schedule the
    /// first wait of the outage. No errno is inspected.
    fn fail(&mut self, err: &io::Error) {
        let _ = self.transport.close();
        self.open = false;
        self.unavailable = true;
        let now = (self.now)();
        self.retry_at_ms = Some(now.saturating_add(RECONNECT_INITIAL_MS));
        // If the scheduled reopen fails, the next wait is already doubled.
        self.next_wait_ms = RECONNECT_INITIAL_MS * 2;
        self.log(LinkLevel::Warn, format!("CAN bus error: {err}"));
    }
}

/// `EAGAIN`/`EWOULDBLOCK`/`EINTR` are retry signals, not transport failures.
/// [`SocketCanDevice::read_frame`] consumes them; this keeps a hand-rolled
/// transport from turning one into a reconnect.
fn is_retry_signal(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn is_transient_tx_error(err: &io::Error) -> bool {
    is_retry_signal(err) || err.raw_os_error() == Some(libc::ENOBUFS)
}

impl<T: CanTransport> CanDevice for ReconnectingCanDevice<T> {
    fn recv(&mut self) -> Option<Frame> {
        self.refresh();
        if !self.open {
            return None;
        }
        match self.transport.read() {
            Ok(frame) => frame,
            Err(e) if is_retry_signal(&e) => None,
            Err(e) => {
                self.fail(&e);
                None
            }
        }
    }

    fn send(&mut self, frame: &Frame) {
        self.refresh();
        // A reopened socket has not proven itself yet: transmitting would talk
        // to a bus the controller has not been heard on.
        if !self.open || self.unavailable {
            return;
        }
        if let Err(e) = self.transport.write(frame) {
            if is_transient_tx_error(&e) {
                self.log(LinkLevel::Warn, format!("CAN transmit dropped: {e}"));
            } else {
                self.fail(&e);
            }
        }
    }

    fn link_sample(&mut self) -> Option<LinkSample> {
        self.refresh();
        if !self.open || self.unavailable {
            return None;
        }
        self.transport.link_sample()
    }

    fn unavailable(&self) -> Option<&'static str> {
        if self.unavailable {
            Some(UNAVAILABLE_CAUSE)
        } else {
            None
        }
    }

    fn note_frame_accepted(&mut self) {
        if self.open {
            self.unavailable = false;
        }
    }

    fn shutdown(&mut self) {
        ReconnectingCanDevice::shutdown(self);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/backend/reconnect.rs"]
mod tests;
