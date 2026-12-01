//! The cloud transport seam.
//!
//! The WebSocket client to `uplink-server` sits behind [`CloudLink`]: tests
//! supply a scripted implementation, while production uses the `ws://`/`wss://`
//! client in [`crate::ws`].
//!
//! The transport is text frames; framing, auth and the protocol live in
//! [`crate::protocol`] and [`crate::service`], so this trait stays this small.

use std::fmt;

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

/// A client WebSocket to the cloud. `recv` is non-blocking — it returns `None`
/// when no frame is pending — so the service never sleeps.
pub trait CloudLink {
    /// Dial `server_url`. Fails when the cloud is unreachable.
    fn connect(&mut self, server_url: &str) -> Result<(), LinkError>;
    /// Send one text frame.
    fn send(&mut self, frame: &str) -> Result<(), LinkError>;
    /// The next pending server frame, or `None` if none arrived.
    fn recv(&mut self) -> Result<Option<String>, LinkError>;
    /// Drop the connection (idempotent).
    fn close(&mut self);
}
