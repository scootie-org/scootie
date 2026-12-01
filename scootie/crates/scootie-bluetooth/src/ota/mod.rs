//! The phone-driven OTA tunnel: protocol vectors, the transfer state machine
//! and the install handoff seam.

pub mod dbc_handoff;
pub mod handoff;
pub mod receiver;
pub mod types;
pub mod version;

pub use receiver::{Control, Host, Receiver, State, Status, INHIBITOR_ID};
pub use types::{Component, RangeOpen};
