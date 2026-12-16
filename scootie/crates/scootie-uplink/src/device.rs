//! The cloud transport seam.
//!
//! The WebSocket client to `uplink-server` sits behind [`CloudLink`]: tests
//! supply a scripted implementation, while production uses the `ws://`/`wss://`
//! client in [`crate::ws`].
//!
//! The transport carries WebSocket text and binary frames; the protocol
//! version chosen during auth decides which kind the service sends.

use std::fmt;
use std::time::Duration;

/// A transport failure. Never a panic; the service carries it into its reconnect
/// ladder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Dial failed or the connection dropped.
    Offline(String),
    /// A frame could not be written.
    Io(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Offline(s) => write!(f, "offline: {s}"),
            LinkError::Io(s) => write!(f, "io: {s}"),
        }
    }
}

/// One WebSocket application frame. Authentication always uses text; after
/// v1 negotiation all application frames use binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
}

impl Frame {
    pub fn text(&self) -> Option<&str> {
        match self {
            Frame::Text(text) => Some(text),
            Frame::Binary(_) => None,
        }
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Frame::Text(_) => None,
            Frame::Binary(bytes) => Some(bytes),
        }
    }
}

/// Non-blocking connection attempt state returned by [`CloudLink::start_connect`] / [`CloudLink::poll_connect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectPoll {
    Pending,
    Ready,
    Failed(LinkError),
}

/// A client WebSocket to the cloud. `recv` and `flush` are non-blocking so the
/// service main loop never stalls on network I/O.
pub trait CloudLink {
    /// Dial `server_url`. Fails when the cloud is unreachable.
    fn connect(&mut self, server_url: &str) -> Result<(), LinkError>;
    /// Start dialing `server_url` without blocking the main loop.
    fn start_connect(&mut self, server_url: &str) -> ConnectPoll {
        match self.connect(server_url) {
            Ok(()) => ConnectPoll::Ready,
            Err(e) => ConnectPoll::Failed(e),
        }
    }
    /// Poll an in-flight connection started by [`CloudLink::start_connect`].
    fn poll_connect(&mut self) -> ConnectPoll {
        ConnectPoll::Pending
    }
    /// Send one text or binary frame.
    fn send(&mut self, frame: Frame) -> Result<(), LinkError>;
    /// True when buffered outbound bytes still await socket writability (`POLLOUT`).
    fn wants_flush(&self) -> bool {
        false
    }
    /// Perform a non-blocking flush of buffered outbound bytes.
    fn flush(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    /// The next pending server frame, or `None` if none arrived.
    fn recv(&mut self) -> Result<Option<Frame>, LinkError>;
    /// True when any inbound activity (including ping/pong) happened since the
    /// previous call. The service uses this to refresh its liveness deadline.
    fn take_inbound_activity(&mut self) -> bool {
        false
    }
    /// True when no inbound frame or WebSocket ping/pong arrived for `timeout`.
    fn stale(&self, _timeout: Duration) -> bool {
        false
    }
    /// Drop the connection (idempotent).
    fn close(&mut self);
}
