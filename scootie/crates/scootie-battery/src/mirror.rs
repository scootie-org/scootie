//! Bus inputs watched by the battery FSM, kept current by subscription.
//!
//! Delegates to [`scootie_bus::StateMirror`] over a single broker connection
//! with one subscription per watched field and a generation counter that reader
//! workers wait on, avoiding periodic polling when the bus is quiet.
//!
//! [`crate::service::Service::pump`] reads the bus directly for synchronous
//! tests; production feeds the same path through [`BusMirror::snapshot`].

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::Hash;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{StateMirror, StopHandle};

/// Every field the service reacts to.
pub const WATCHED: [(StateKey, &str); 8] = [
    (StateKey::Vehicle, "state"),
    (StateKey::Vehicle, "seatbox:lock"),
    (StateKey::AuxBattery, "voltage"),
    (
        StateKey::Settings,
        "scooter.battery-keep-active-on-seatbox-open",
    ),
    (StateKey::Settings, "scooter.max-voltage-delta"),
    (
        StateKey::Settings,
        "scooter.battery-aux-low-keep-active-enter-mv",
    ),
    (
        StateKey::Settings,
        "scooter.battery-aux-low-keep-active-exit-mv",
    ),
    (StateKey::Settings, "scooter.dual-battery"),
];

/// The three hashes the FSM consults, as one value.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub vehicle: Hash,
    pub aux: Hash,
    pub settings: Hash,
}

/// Current inputs plus a change counter, backed by [`StateMirror`].
/// Cloneable by `Arc`.
pub struct BusMirror {
    inner: StateMirror,
}

impl BusMirror {
    /// Start the background subscriber against `socket` for every field in
    /// [`WATCHED`]. Signaling `stop` (or calling [`BusMirror::stop`]) exits the
    /// background thread and wakes waiters immediately.
    pub fn start(socket: impl Into<PathBuf>, stop: StopHandle) -> Arc<BusMirror> {
        let mut builder = StateMirror::builder();
        for &(key, field) in &WATCHED {
            builder = builder.state(key, field);
        }
        Arc::new(BusMirror {
            inner: builder.start(socket, stop),
        })
    }

    /// Block up to `timeout` until the mirror completes its initial seed.
    pub fn wait_connected(&self, timeout: Duration) -> bool {
        self.inner.wait_connected(timeout)
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }

    pub fn snapshot(&self) -> Inputs {
        Inputs {
            vehicle: self.inner.get_hash(StateKey::Vehicle),
            aux: self.inner.get_hash(StateKey::AuxBattery),
            settings: self.inner.get_hash(StateKey::Settings),
        }
    }

    /// Block until the generation differs from `seen`, the mirror stops, or
    /// `timeout` elapses. Returns the generation observed on wake — the caller
    /// compares it.
    pub fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        self.inner.wait_change(seen, timeout)
    }

    /// Wake any workers blocked in [`BusMirror::wait`] without mutating state.
    pub fn wake_waiters(&self) {
        self.inner.wake_waiters();
    }

    /// Signal the background subscriber thread to exit, wake any waiters, and
    /// join the subscriber thread.
    pub fn stop(&self) {
        self.inner.stop();
    }
}
